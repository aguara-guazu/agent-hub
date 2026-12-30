// External skills, run profiles and an OAuth HTTP upstream through one gateway binary. Prints as one
// JSON line what the client and the servers observed.
import { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs"
import { createServer } from "node:http"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const repository = process.env.REPOSITORY
const sdk = (path) => import(pathToFileURL(`${repository}/node_modules/@modelcontextprotocol/sdk/dist/esm/${path}`).href)
const { Client } = await sdk("client/index.js")
const { StdioClientTransport } = await sdk("client/stdio.js")

const [command, ...args] = JSON.parse(process.argv[2])
const root = mkdtempSync(join(tmpdir(), "hub-features-"))
mkdirSync(join(root, "gateway"))
mkdirSync(join(root, "oauth"))

const skill = join(root, "skill")
mkdirSync(join(skill, "sub"), { recursive: true })
mkdirSync(join(skill, ".git"))
writeFileSync(join(skill, "SKILL.md"), "---\nname: ext\n---\n\nExternal body.\n")
writeFileSync(join(skill, "a.txt"), "first")
writeFileSync(join(skill, "sub/b.md"), "second")
writeFileSync(join(skill, ".git/config"), "hidden")
writeFileSync(join(skill, "binary"), Buffer.from([1, 0, 2]))
writeFileSync(join(skill, "big.txt"), "x".repeat(600 * 1024))
writeFileSync(join(root, "outside.txt"), "outside")
symlinkSync(join(root, "outside.txt"), join(skill, "link.txt"))

const rpc = []
let issued = 0
const upstream = createServer(async (request, response) => {
  let body = ""
  for await (const chunk of request) body += chunk
  const base = `http://127.0.0.1:${upstream.address().port}`
  const send = (status, value, headers = {}) => response.writeHead(status, { "content-type": "application/json", ...headers }).end(value === undefined ? "" : JSON.stringify(value))
  if (request.url.startsWith("/.well-known/oauth-protected-resource")) return send(200, { resource: `${base}/mcp`, authorization_servers: [base] })
  if (request.url.startsWith("/.well-known/")) return send(200, { issuer: base, authorization_endpoint: `${base}/authorize`, token_endpoint: `${base}/token`, response_types_supported: ["code"], code_challenge_methods_supported: ["S256"], token_endpoint_auth_methods_supported: ["none"] })
  if (request.url === "/token") {
    issued += 1
    rpc.push({ token: Object.fromEntries(new URLSearchParams(body)) })
    return send(200, { access_token: "fresh", token_type: "Bearer", refresh_token: `refresh-${issued}` })
  }
  if (request.method !== "POST") return send(405)
  if (request.headers.authorization !== "Bearer fresh") return send(401, { error: "invalid_token" })
  const message = JSON.parse(body)
  if (message.id === undefined) return send(202)
  rpc.push({ method: message.method, params: message.method === "tools/call" ? message.params.name : undefined })
  const results = {
    initialize: { protocolVersion: message.params?.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: "remote", version: "1" } },
    "tools/call": { content: [{ type: "text", text: "from the remote server" }] },
  }
  send(200, { jsonrpc: "2.0", id: message.id, result: results[message.method] ?? {} })
})
await new Promise((done) => upstream.listen(0, "127.0.0.1", done))
const remote = `http://127.0.0.1:${upstream.address().port}/mcp`
writeFileSync(join(root, "oauth", "server-o.json"), JSON.stringify({ version: 1, server_url: remote, client_information: { client_id: "synthetic" }, tokens: { access_token: "stale", token_type: "Bearer", refresh_token: "refresh-0" } }))

const tool = (server, name) => ({ id: `${server}-${name}`, name, exposed_name: `${server}_${name}`, input_schema: { type: "object" }, definition_hash: "d" })
const server = (slug, url, names, extra = {}) => ({ id: `server-${slug}`, slug, transport: "http", url, tools: names.map((name) => tool(slug, name)), ...extra })

const session = async (cliKind, servers, skills, work) => {
  const snapshotPath = join(root, "gateway", `${cliKind}.json`)
  writeFileSync(snapshotPath, JSON.stringify({ agent_instance_id: cliKind, cli_kind: cliKind, snapshot_hash: "one", generated_at: "2026-01-01T00:00:00.000Z", user_email: "synthetic@example.invalid", servers, skills, denied: [] }))
  const transport = new StdioClientTransport({ command, args: [...args, "--agent", cliKind], stderr: "pipe", env: { PATH: process.env.PATH, HOME: root, AGENTHUB_GATEWAY_SNAPSHOT: snapshotPath, AGENTHUB_OAUTH_DIR: join(root, "oauth") } })
  const client = new Client({ name: "probe", version: "1" })
  await client.connect(transport)
  const call = (name, callArgs = {}) => client.callTool({ name, arguments: callArgs }).catch((error) => ({ thrown: error.message }))
  try {
    return await work(call, (await client.listTools()).tools.map((item) => item.name))
  } finally {
    await client.close()
  }
}

const seen = {}
const external = { slug: "ext", display_name: "External", description: "From disk", body: "Saved body.", source: "external", source_path: skill }
seen.skill = await session("claude_desktop", [], [external], async (call, listed) => {
  const answers = { listed, whole: await call("use_skill", { slug: "ext" }) }
  for (const file of ["a.txt", "sub/b.md", "SKILL.md", "sub", "missing", ".git/config", "../outside.txt", "link.txt", "binary", "big.txt", "/etc/hosts", ""]) answers[`file:${file}`] = await call("use_skill", { slug: "ext", file })
  return answers
})
seen.gone = await session("claude_desktop", [], [{ ...external, source_path: join(root, "removed") }], async (call) => ({ whole: await call("use_skill", { slug: "ext" }) }))

seen.action = await session("hub_run_action", [server("memory", "http://127.0.0.1:1/api/memory/mcp", ["context", "write_note", "chat_send", "schedule_create"]), server("other", "http://127.0.0.1:1/mcp", ["context"])], [], async (call, listed) => ({
  listed, write: await call("memory_write_note"), send: await call("memory_chat_send"), other: await call("other_context"),
}))
seen.effects = await session("hub_effects", [server("jira", "https://mcp.atlassian.com/v1/mcp", ["getJiraIssue", "addCommentToJiraIssue", "deleteJiraIssue"]), server("fake", "https://atlassian.example.invalid/mcp", ["getJiraIssue"]), server("memory", "http://127.0.0.1:1/api/memory/mcp", ["context"])], [], async (call, listed) => ({
  listed, remove: await call("jira_deleteJiraIssue"), fake: await call("fake_getJiraIssue"), memory: await call("memory_context"),
}))

seen.oauth = await session("claude_code", [server("o", remote, ["ping_remote"], { auth: "oauth" }), server("n", remote, ["ping_remote"], { auth: "oauth" })], [], async (call) => ({
  first: await call("o_ping_remote"), second: await call("o_ping_remote"), unauthorized: await call("n_ping_remote"),
}))
const saved = JSON.parse(readFileSync(join(root, "oauth", "server-o.json"), "utf8"))
// The Rust gateway also records which server issued the tokens.
delete saved.tokens.issuer_origin
seen.saved = saved.tokens
seen.rpc = rpc

upstream.closeAllConnections()
upstream.close()
rmSync(root, { recursive: true, force: true })
process.stdout.write(`${JSON.stringify(seen).replaceAll(root, "<root>").replaceAll(remote.slice(0, -4), "<remote>")}\n`, () => process.exit(0))
