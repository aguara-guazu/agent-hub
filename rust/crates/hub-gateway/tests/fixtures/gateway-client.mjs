// The SDK client of 1.0.1 against one gateway binary, with a synthetic core. Prints as one JSON
// line what the client and the core observed.
import { mkdirSync, mkdtempSync, renameSync, rmSync, writeFileSync } from "node:fs"
import { createServer } from "node:http"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const repository = process.env.REPOSITORY
const sdk = (path) => import(pathToFileURL(`${repository}/node_modules/@modelcontextprotocol/sdk/dist/esm/${path}`).href)
const { Client } = await sdk("client/index.js")
const { StdioClientTransport } = await sdk("client/stdio.js")
const { ToolListChangedNotificationSchema } = await sdk("types.js")

const [command, ...args] = JSON.parse(process.argv[2])
const upstream = join(import.meta.dirname, "../../../hub-mcp/tests/fixtures/sdk-server.mjs")
const root = mkdtempSync(join(tmpdir(), "hub-gateway-"))
const snapshotPath = join(root, "gateway", "agent-1.json")
mkdirSync(join(root, "gateway"))

const tool = (name, extra = {}) => ({ id: `tool-${name}`, name, exposed_name: `srv_${name}`, input_schema: { type: "object", properties: {} }, definition_hash: "d", ...extra })
const snapshot = (hash, tools, denied) => ({
  agent_instance_id: "agent-1", cli_kind: "claude_desktop", snapshot_hash: hash, generated_at: "2026-01-01T00:00:00.000Z", user_email: "synthetic@example.invalid",
  servers: [{ id: "server-1", slug: "srv", transport: "stdio", command: process.execPath, args: [upstream], env: { REPOSITORY: repository }, tools }],
  skills: [{ slug: "notes", display_name: "Notes", description: "Take notes", body: "Write them down." }],
  denied,
})
const write = (value) => {
  writeFileSync(`${snapshotPath}.tmp`, JSON.stringify(value))
  renameSync(`${snapshotPath}.tmp`, snapshotPath)
}
const off = [
  { resource_type: "mcp_tool", slug: "srv/hidden", resource_id: "r1", source: "user", detail: "not now" },
  { resource_type: "mcp_server", slug: "gone", resource_id: "r2", source: "project", detail: "" },
]
write(snapshot("one", [tool("echo", { title: "Echo", description: "Says it back" }), tool("boom")], off))

const core = []
const control = createServer(async (request, response) => {
  let body = ""
  for await (const chunk of request) body += chunk
  const path = request.url.split("?")[0]
  const record = body ? JSON.parse(body) : null
  if (record) delete record.duration_ms
  if (path !== "/api/policy/snapshot/agent-1") core.push({ path, authorization: request.headers.authorization, record })
  response.writeHead(path.startsWith("/api/policy/") ? 304 : 200).end()
})
await new Promise((done) => control.listen(0, "127.0.0.1", done))

const env = {
  PATH: process.env.PATH, HOME: root,
  AGENTHUB_GATEWAY_SNAPSHOT: snapshotPath,
  AGENTHUBD_URL: `http://127.0.0.1:${control.address().port}/`,
  AGENTHUB_GATEWAY_TOKEN: "synthetic-token",
}
const transport = new StdioClientTransport({ command, args: [...args, "--agent", "agent-1"], env, stderr: "pipe" })
const client = new Client({ name: "probe", version: "1" })
let changed
const notified = new Promise((resolve) => { changed = resolve })
client.setNotificationHandler(ToolListChangedNotificationSchema, () => changed(true))
await client.connect(transport)

const call = (name, callArgs) => client.callTool({ name, arguments: callArgs }).catch((error) => ({ thrown: error.message }))
const seen = {
  version: client.getServerVersion(),
  capabilities: client.getServerCapabilities(),
  instructions: client.getInstructions(),
  tools: (await client.listTools()).tools,
  echo: await call("srv_echo", { b: 1, a: "x" }),
  boom: await call("srv_boom", {}),
  hidden: await call("srv_hidden", {}),
  gone: await call("gone_thing", {}),
  unknown: await call("nothing", {}),
  skill: await call("use_skill", { slug: " notes " }),
  noSkill: await call("use_skill", { slug: "absent" }),
  noFile: await call("use_skill", { slug: "notes", file: "a.txt" }),
}
write(snapshot("two", [tool("boom")], [{ resource_type: "mcp_tool", slug: "srv/echo", resource_id: "r3", source: "user", detail: "off" }]))
seen.notified = await Promise.race([notified, new Promise((resolve) => setTimeout(resolve, 5_000, false))])
seen.afterOff = await call("srv_echo", {})
seen.after = (await client.listTools()).tools.map((item) => item.name)
await client.close()
seen.core = core
control.close()
rmSync(root, { recursive: true, force: true })
process.stdout.write(`${JSON.stringify(seen)}\n`)
