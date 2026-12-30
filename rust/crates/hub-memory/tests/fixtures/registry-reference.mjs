// What 1.0.3 lists, refuses and lets through with each combination of switches. Prints JSON.
import { createRequire } from "node:module"
import { mkdtempSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const root = process.env.REPOSITORY
const load = (path) => import(pathToFileURL(`${root}/packages/${path}`).href)
const { default: fastify } = await import(pathToFileURL(createRequire(`${root}/packages/core/package.json`).resolve("fastify")).href)
const { MemoryOperations, memoryTools, READ_OPERATIONS } = await load("memory/dist/operations.js")
const { registerMemoryMcp } = await load("memory/dist/mcp/routes.js")
const { registerMemory } = await load("memory/dist/routes.js")
const { MemoryError } = await load("memory/dist/contracts.js")
const { installModuleGuards } = await load("core/dist/modules/routes.js")
const { appModules, routeModules } = await load("shared/dist/modules/index.js")

const ids = appModules.map(({ id }) => id)
const worlds = [
  { off: [], collaboration: true }, { off: [], collaboration: false }, { off: ids, collaboration: true },
  ...ids.map((id) => ({ off: [id], collaboration: true })),
]
const agent = { agent_id: "a", cli_kind: "kiro", client: "", session_id: "synthetic-session", cwd: null }
const callers = [{ actor: "user" }, { actor: "mcp", agent }, { actor: "mcp" }]
const calls = [...memoryTools.map(({ name }) => [name, {}]), ["save_task", { jira: {} }], ["save_task", { jira: "" }], ["skill_reference", { section: "memory-tools" }],
  ["nope", {}], ["chat_nope", {}], ["team_nope", {}], ["schedule_nope", {}]].map(([name, input]) => [name, { ...input, unexpected: 1 }])

let world = worlds[0]
const enabled = (id) => !world.off.includes(id)
const refusals = [/ está desactivado en Ajustes$/, /^La colaboración está desactivada en Ajustes$/, /^La colaboración por MCP requiere /, /^Operación de memoria inexistente$/]
const reached = async () => { throw new Error("reached") }
const operations = Object.assign(Object.create(MemoryOperations.prototype), {
  moduleEnabled: enabled, collaborationEnabled: () => world.collaboration, jobsChanged() {},
  store: { db: { query: async () => [{}] } }, chat: { call: reached }, interhubTools: { call: reached }, teams: { call: reached }, schedules: {}, connections: { call: reached },
})

// Every route of the service with the guard of the core around it.
const directory = mkdtempSync(join(tmpdir(), "hub-memory-registry-"))
const app = fastify(), routes = []
const store = { setting: (key) => (appModules.some((module) => module.setting === key && world.off.includes(module.id)) ? "0" : "1") }
const session = async (request) => {
  if (request.headers.authorization !== "session") throw Object.assign(new Error("sin sesión"), { statusCode: 401 })
  return { id: "user" }
}
app.addHook("onRoute", ({ method, url, preHandler, bodyLimit }) => {
  for (const one of [method].flat()) if (one !== "HEAD") routes.push({ method: one, path: url, guarded: !!preHandler, limit: bodyLimit ?? null })
})
installModuleGuards(app, store, session)
registerMemory(app, { directory, baseUrl: "http://127.0.0.1:1", authorize: session, authorizeUpdate: session, authorizeChatAgent: session, authorizeUsageAgent: session,
  authorizeInstalledAgent: session, moduleEnabled: enabled, collaborationEnabled: () => world.collaboration, worker: false })
await app.ready()

const mcp = fastify()
registerMemoryMcp(mcp, { vault: { mcpCredential: () => ({ token: "t", reference: "r" }) }, afterFirstMcp() {}, get: async () => ({ db: { query: async () => [] } }) }, enabled, () => world.collaboration)
const address = await mcp.listen({ port: 0, host: "127.0.0.1" })
async function listed() {
  const headers = { authorization: "t", "content-type": "application/json", accept: "application/json, text/event-stream" }
  const response = await fetch(`${address}/api/memory/mcp`, { method: "POST", headers, body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/list" }) })
  return response.ok ? (await response.json()).result.tools.map(({ name }) => name) : null
}

const seen = []
for (world of worlds) {
  const answers = []
  for (const [name, input] of calls) for (const caller of callers) {
    let answer = "reached"
    try { await operations.call(name, input, caller.actor, caller.agent) } catch (error) {
      if (error instanceof MemoryError && refusals.some((text) => text.test(error.message))) answer = [error.statusCode, error.code ?? null, error.message]
    }
    answers.push(answer)
  }
  const refused = []
  for (const { method, path } of routes) for (const authorization of ["session", "nobody"]) {
    const off = await gate(method, path, authorization)
    refused.push(off)
  }
  seen.push({ ...world, tools: await listed(), answers, refused })
}
/** Only the routes with a module off are asked: the others would run their handler. */
async function gate(method, path, authorization) {
  const exempt = (method === "GET" && ["/api/memory/recordings/settings", "/api/memory/recordings/upcoming"].includes(path)) || path === "/api/memory/mcp" || (method === "POST" && path === "/api/memory/recordings")
  if (exempt || routeModules(path).every(enabled)) return "reached"
  const response = await app.inject({ method, url: path.replace(/:\w+/g, "x"), headers: { authorization }, ...(["GET", "DELETE"].includes(method) ? {} : { payload: {} }) })
  return response.statusCode === 401 ? 401 : [response.statusCode, response.json()]
}
await mcp.close()
await app.close().catch(() => {})
rmSync(directory, { recursive: true, force: true, maxRetries: 5 })
process.stdout.write(JSON.stringify({ read: [...READ_OPERATIONS], tools: memoryTools, calls, callers, routes, seen }), () => process.exit(0))
