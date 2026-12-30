// Several gateways of one agent over one outbox folder, filled as the hooks of 1.0.1 fill it,
// against a synthetic memory server. Prints as one JSON line how often each delivery arrived.
import { spawn } from "node:child_process"
import { mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs"
import { createServer } from "node:http"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const repository = process.env.REPOSITORY
const dist = (file) => import(pathToFileURL(`${repository}/packages/gateway/dist/${file}`).href)
const { MemoryOutbox, integrationDirectory } = await dist("memory-outbox.js")

const { gateways, deliveries, answerAfterMs, kill } = JSON.parse(process.argv[2])
const sleep = (ms) => new Promise((done) => setTimeout(done, ms))
const arrived = {}
// Node's fetch names itself; the Rust client does not.
const senders = {}
const memory = createServer(async (request, response) => {
  let body = ""
  for await (const chunk of request) body += chunk
  if (request.method !== "POST") return response.writeHead(405).end()
  const { id, method, params } = JSON.parse(body)
  if (id === undefined) return response.writeHead(202).end()
  let result = {}
  if (method === "initialize") result = { protocolVersion: params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: "memory", version: "1" } }
  if (method === "tools/call") {
    const key = params.arguments.key
    arrived[key] = (arrived[key] ?? 0) + 1
    const sender = request.headers["user-agent"] === undefined ? "rust" : "node"
    senders[sender] = (senders[sender] ?? 0) + 1
    await sleep(answerAfterMs)
    result = { content: [{ type: "text", text: "{}" }] }
  }
  response.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify({ jsonrpc: "2.0", id, result }))
})
await new Promise((done) => memory.listen(0, "127.0.0.1", done))

const root = mkdtempSync(join(tmpdir(), "hub-outbox-"))
mkdirSync(join(root, "gateway"))
const snapshotPath = join(root, "gateway", "agent-1.json")
writeFileSync(snapshotPath, JSON.stringify({
  agent_instance_id: "agent-1", cli_kind: "claude_code", snapshot_hash: "one", skills: [], denied: [],
  servers: [{ id: "m", slug: "hub", transport: "http", url: `http://127.0.0.1:${memory.address().port}/api/memory/mcp`,
    tools: [{ id: "n", name: "finish_notes", exposed_name: "memory_finish_notes", definition_hash: "d" }] }],
}))
const directory = integrationDirectory(root, "agent-1")
const outbox = new MemoryOutbox(directory)
const env = { PATH: process.env.PATH, HOME: root, AGENTHUB_GATEWAY_SNAPSHOT: snapshotPath }
const running = []
const start = async ([command, ...args], at) => {
  const child = spawn(command, [...args, "--agent", "agent-1"], { env, stdio: ["pipe", "pipe", "ignore"] })
  child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "probe", version: "1" } } })}\n`)
  running[at] = { child, exited: new Promise((done) => child.once("exit", done)) }
  await new Promise((done) => child.stdout.once("data", done))
}

const enqueue = (key) => outbox.enqueue({ operation: "finish_notes", args: { reason: "turn_end", key }, meta: {} })
const queued = () => readdirSync(directory).filter((name) => name.endsWith(".json")).length
const isNode = ([command]) => command === "node"
const starting = (which) => Promise.all(gateways.map((gateway, at) => which(gateway) && start(gateway, at)))
// The watcher of 1.0.3 misses what happens before the system starts it, and then waits for the
// next change of the folder. It is running once a delivery leaves. The Rust gateway gets no help.
await starting(isNode)
if (gateways.some(isNode)) {
  await enqueue("first")
  const limit = Date.now() + 60_000
  while (queued() > 0) {
    if (Date.now() > limit) throw new Error("the watcher of 1.0.3 did not start")
    await sleep(100)
    writeFileSync(join(directory, "wake.json"), "")
    rmSync(join(directory, "wake.json"))
  }
  delete arrived.first
  delete senders.node
}
await starting((gateway) => !isNode(gateway))
for (let key = 0; key < deliveries; key += 1) {
  await enqueue(`k${key}`)
  if (key % 7 === 0) await sleep(40)
}
let killedWhileSending = false
if (kill !== null) {
  while (Object.keys(arrived).length === 0) await sleep(5)
  running[kill].child.kill("SIGKILL")
  killedWhileSending = true
}
const limit = Date.now() + 90_000
while (queued() > 0 && Date.now() < limit) await sleep(100)
const left = queued()
for (const { child } of running) child.stdin.end()
await Promise.all(running.map((item) => item.exited))
memory.closeAllConnections()
memory.close()
rmSync(root, { recursive: true, force: true })
process.stdout.write(`${JSON.stringify({ arrived, senders, left, killedWhileSending })}\n`)
process.exit(0)
