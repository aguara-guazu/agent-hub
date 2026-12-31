// The memory and the Jira mirror of an isolated 1.0.1 hub, reached through one gateway command.
// Prints as one JSON line what the hub holds after each phase.
import { cpSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { createServer } from "node:http"
import { createHash } from "node:crypto"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { setTimeout as sleep } from "node:timers/promises"
import { pathToFileURL } from "node:url"

const repository = process.env.REPOSITORY
const load = (path) => import(pathToFileURL(`${repository}/${path}`).href)
const { Client } = await load("node_modules/@modelcontextprotocol/sdk/dist/esm/client/index.js")
const { StdioClientTransport } = await load("node_modules/@modelcontextprotocol/sdk/dist/esm/client/stdio.js")
process.env.AGENTHUB_REFERENCE ??= repository
const { Hub, DEFAULT_COMMANDS, prepareSandbox, freePort } = await import("../../../../../tests/parity/hub.mjs")

const [command, ...args] = JSON.parse(process.argv[2])
const directory = mkdtempSync(join(tmpdir(), "hub-memory-e2e-"))
const root = await prepareSandbox(join(directory, "hub"))
const port = await freePort()
let hub = new Hub({ label: "memory", root, port, commands: DEFAULT_COMMANDS })
await hub.start()

const rpc = async (method, params) => {
  const response = await hub.request("POST", "/api/memory/mcp", { auth: "mcp", body: { jsonrpc: "2.0", id: 1, method, params }, headers: { accept: "application/json, text/event-stream" } })
  if (response.status !== 200 || response.body.error) throw new Error(`${method}: ${JSON.stringify(response.body)}`)
  return response.body.result
}
const memory = async (name, input) => {
  const result = await rpc("tools/call", { name, arguments: input })
  if (result.isError) throw new Error(`${name}: ${result.content[0].text}`)
  return JSON.parse(result.content[0].text)
}
await memory("create_entity", { kind: "project", title: "Synthetic project", data: { jira_project_key: "PAR" } })

const gatewayRoot = join(directory, "gateway-state")
const snapshotPath = join(gatewayRoot, "gateway", "agent-1.json")
mkdirSync(join(gatewayRoot, "gateway"), { recursive: true })
mkdirSync(join(directory, "work"))
const tool = (server, name) => ({ id: `tool-${server}-${name}`, name, exposed_name: `${server}_${name}`, input_schema: { type: "object" }, definition_hash: "d" })
const writeSnapshot = () => writeFileSync(snapshotPath, JSON.stringify({
  agent_instance_id: "agent-1", cli_kind: "claude_code", snapshot_hash: "one", generated_at: "2026-01-01T00:00:00.000Z", user_email: "synthetic@example.invalid",
  servers: [
    { id: "memory", slug: "memory", transport: "http", url: `http://127.0.0.1:${port}/api/memory/mcp`, headers: { Authorization: hub.mcpToken }, tools: ["write_note", "finish_notes", "sync_tasks"].map((name) => tool("memory", name)) },
    { id: "jira", slug: "jira", transport: "stdio", command: process.execPath, args: [join(import.meta.dirname, "jira-server.mjs")], env: { REPOSITORY: repository, JIRA_STATE: join(directory, "jira.json") }, tools: ["getJiraIssue", "searchJiraIssuesUsingJql", "editJiraIssue", "createJiraIssue"].map((name) => tool("jira", name)) },
  ],
  skills: [], denied: [],
}))
writeSnapshot()

const control = createServer((request, response) => {
  request.resume()
  request.on("end", () => response.writeHead(request.url.startsWith("/api/policy/") ? 304 : 200).end())
})
await new Promise((done) => control.listen(0, "127.0.0.1", done))

const outbox = join(gatewayRoot, "memory-delivery", createHash("sha256").update("agent-1").digest("hex"))
const queued = () => { try { return readdirSync(outbox).filter((name) => name.endsWith(".json")) } catch { return [] } }
const drained = async () => {
  for (let attempt = 0; queued().length; attempt += 1) {
    if (attempt > 600) throw new Error(`still queued: ${queued().length}`)
    await sleep(100)
  }
}

const gateway = async (work) => {
  const transport = new StdioClientTransport({
    command, args: [...args, "--agent", "agent-1"], cwd: join(directory, "work"), stderr: "pipe",
    env: { PATH: `${join(root, "bin")}:/usr/bin:/bin`, HOME: join(root, "home"), AGENTHUB_GATEWAY_SNAPSHOT: snapshotPath, AGENTHUBD_URL: `http://127.0.0.1:${control.address().port}/`, AGENTHUB_GATEWAY_TOKEN: "synthetic-token" },
  })
  const client = new Client({ name: "probe", version: "1" })
  await client.connect(transport)
  await client.listTools()
  const call = async (name, input) => {
    const result = await client.callTool({ name, arguments: input })
    if (result.isError) throw new Error(`${name}: ${result.content[0].text}`)
    return result
  }
  try { await work(call) } finally { await client.close() }
}

// Ids and clocks differ on every run; what is compared keeps the rest.
const VOLATILE = /^(id|.*_id|.*_at|session|author|agent_label|created_by|updated_by|actor|cwd|path)$/
const stable = (value) => Array.isArray(value) ? value.map(stable)
  : value && typeof value === "object" ? Object.fromEntries(Object.entries(value).filter(([key]) => !VOLATILE.test(key)).map(([key, item]) => [key, stable(item)]))
    : value
// Tasks of one batch share their timestamps, so they are ordered by key; each one with its history.
const held = async () => {
  const { items } = await memory("list_tasks", {})
  items.sort((a, b) => a.external_key.localeCompare(b.external_key))
  const tasks = []
  for (const { id } of items) tasks.push(await memory("get_task", { id }))
  const notes = (await memory("list_notes", {})).items.sort((a, b) => a.text.localeCompare(b.text))
  return { tasks, notes }
}

const seen = {}
await gateway(async (call) => {
  await call("jira_searchJiraIssuesUsingJql", { cloudId: "c-1", jql: "project = PAR" })
  await call("jira_createJiraIssue", { cloudId: "c-1", projectKey: "PAR", summary: "Third synthetic issue" })
  await call("memory_write_note", { text: "First synthetic note" })
  await drained()
})
seen.online = stable(await held())

await gateway(async (call) => {
  await call("memory_write_note", { text: "Note left open while the hub goes away" })
  await hub.stop()
  await call("jira_editJiraIssue", { cloudId: "c-1", issueIdOrKey: "PAR-1", fields: { summary: "Edited while the hub was away" } })
  // The mirror runs after the answer: both versions enqueue it shortly afterwards.
  for (let attempt = 0; !queued().length && attempt < 100; attempt += 1) await sleep(100)
})
const saved = join(directory, "saved")
cpSync(outbox, saved, { recursive: true })
seen.queuedOffline = queued().length
seen.operations = queued().map((name) => JSON.parse(readFileSync(join(outbox, name), "utf8")).operation).sort()

const restart = async () => {
  hub = new Hub({ label: "memory", root, port, commands: DEFAULT_COMMANDS })
  await hub.start()
  writeSnapshot()
}
await restart()
const due = () => {
  for (const name of queued()) {
    const path = join(outbox, name)
    writeFileSync(path, JSON.stringify({ ...JSON.parse(readFileSync(path, "utf8")), available_at: 0 }))
  }
}
due()
await gateway(drained)
const once = await held()
seen.once = stable(once)

// The same entries again, as after a gateway killed between the send and the removal.
cpSync(saved, outbox, { recursive: true })
due()
await gateway(drained)
const twice = await held()
seen.twice = stable(twice)
await hub.stop()
control.close()
rmSync(directory, { recursive: true, force: true })
process.stdout.write(`${JSON.stringify(seen)}\n`, () => process.exit(0))
