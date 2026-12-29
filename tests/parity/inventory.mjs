import { readdir, readFile, rm } from "node:fs/promises"
import { join, relative } from "node:path"
import { pathToFileURL } from "node:url"
import { DEFAULT_COMMANDS, freePort, HERE, Hub, prepareSandbox, ROOT } from "./hub.mjs"

async function files(root, accept) {
  const entries = await readdir(root, { withFileTypes: true })
  const found = await Promise.all(entries.map(entry => {
    const path = join(root, entry.name)
    if (entry.isDirectory()) return ["dist", "node_modules"].includes(entry.name) ? [] : files(path, accept)
    return accept(path) ? [path] : []
  }))
  return found.flat()
}

const quoted = text => [...text.matchAll(/["']([^"']+)["']/g)].map(match => match[1])
const list = (source, property) => quoted(source.match(new RegExp(`\\b${property}:\\s*\\[([\\s\\S]*?)\\]`))?.[1] ?? "")

export async function declaredModules(root = ROOT) {
  const paths = await files(join(root, "packages/shared/src/modules"), path => path.endsWith(".ts") && !/(definition|index)\.ts$/.test(path))
  const modules = []
  for (const path of paths) {
    const source = await readFile(path, "utf8")
    const crossing = source.match(/routeRequires:\s*\{([^}]*)\}/)?.[1] ?? ""
    modules.push({
      id: source.match(/\bid:\s*["']([^"']+)["']/)[1],
      routes: list(source, "routes"),
      operations: list(source, "operations"),
      operationPrefixes: list(source, "operationPrefixes"),
      requires: list(source, "requires"),
      routeRequires: Object.fromEntries([...crossing.matchAll(/["']([^"']+)["']:\s*\[([^\]]*)\]/g)].map(match => [match[1], quoted(match[2])])),
    })
  }
  return modules.sort((a, b) => a.id.localeCompare(b.id))
}

const under = (path, prefix) => path === prefix || path.startsWith(`${prefix}/`)
const withRequirements = (modules, owners) => [...new Set(owners.flatMap(id => [id, ...modules.find(module => module.id === id).requires]))]

export function routeModules(modules, path) {
  const owners = new Set(modules.filter(module => module.routes.some(prefix => under(path, prefix))).map(module => module.id))
  for (const module of modules.filter(candidate => owners.has(candidate.id))) {
    for (const [prefix, required] of Object.entries(module.routeRequires)) if (under(path, prefix)) required.forEach(id => owners.add(id))
  }
  return withRequirements(modules, [...owners])
}

export function operationModules(modules, name) {
  return withRequirements(modules, modules.filter(module => module.operations.includes(name) || module.operationPrefixes.some(prefix => name.startsWith(prefix))).map(module => module.id))
}

async function sourceRoutes(root) {
  const paths = await files(join(root, "packages"), path => /\/src\/.*(?<!\.test)\.ts$/.test(path))
  const found = new Set()
  for (const path of paths) {
    const source = await readFile(path, "utf8")
    for (const match of source.matchAll(/\b(?:app|fastify|scope)\.(get|post|put|patch|delete|all)\(\s*["'](\/[^"'+]*)["']\s*,/g)) {
      found.add(`${match[1].toUpperCase()} ${match[2]}`)
    }
  }
  return found
}

/** Routes come from the running reference (so generated registrations are included) and are cross-checked against the source. */
async function registeredRoutes(workspace) {
  const root = await prepareSandbox(join(workspace, "inventory"))
  const log = join(root, "routes.log")
  const hub = new Hub({
    label: "inventory", root, port: await freePort(), commands: DEFAULT_COMMANDS,
    env: { NODE_OPTIONS: `--import=${pathToFileURL(join(HERE, "route-hook.mjs")).href}`, PARITY_ROUTE_LOG: log },
  })
  try {
    await hub.start()
    const tools = await hub.request("POST", "/api/memory/mcp", { auth: "mcp", headers: { accept: "application/json, text/event-stream" }, body: { jsonrpc: "2.0", id: 1, method: "tools/list" } })
    const lines = (await readFile(log, "utf8")).trim().split("\n")
    return { lines: [...new Set(lines)], tools: tools.body.result.tools }
  } finally {
    await hub.stop()
    await rm(root, { recursive: true, force: true })
  }
}

async function commands(root) {
  const daemon = await readFile(join(root, "packages/daemon/src/cli.ts"), "utf8")
  const table = daemon.match(/COMMAND_ATTEMPTS[^{]*\{([\s\S]*?)\}/)[1]
  const flags = [...daemon.matchAll(/case '(--[a-z-]+)':/g)].map(match => match[1])
  const scripts = Object.keys(JSON.parse(await readFile(join(root, "package.json"), "utf8")).scripts)
  return [
    { name: "core server", source: "packages/core/src/server.ts" },
    ...[...table.matchAll(/(\w+):/g)].map(match => ({ name: `agenthub ${match[1]}`, source: "packages/daemon/src/cli.ts" })),
    ...(flags.includes("--hook-event") ? [{ name: "agenthub hook-event", source: "packages/daemon/src/cli.ts" }] : []),
    { name: "agenthub-gateway", source: "packages/gateway/src/gateway-cli.ts" },
    ...(await files(join(root, "packages/core/src/modules"), path => path.endsWith("/cli.ts"))).map(path => ({ name: `${relative(join(root, "packages/core/src/modules"), path).split("/")[0]} cli`, source: relative(root, path) })),
    ...scripts.map(name => ({ name: `npm run ${name}`, source: "package.json" })),
  ]
}

export async function buildInventory(workspace) {
  const [modules, source, live, declared] = await Promise.all([declaredModules(), sourceRoutes(ROOT), registeredRoutes(workspace), commands(ROOT)])
  const routes = live.lines
    .map(line => { const [method, path] = line.split(" "); return { method, path } })
    .filter(route => !["HEAD", "OPTIONS"].includes(route.method))
    .map(route => ({ ...route, modules: routeModules(modules, route.path), literal_in_source: source.has(`${route.method} ${route.path}`) || source.has(`ALL ${route.path}`) }))
    .sort((a, b) => `${a.path} ${a.method}`.localeCompare(`${b.path} ${b.method}`))
  const registered = new Set(live.lines)
  return {
    modules,
    routes,
    registrations_including_head_and_options: live.lines.length,
    source_routes_not_registered: [...source].filter(key => !key.startsWith("ALL ") && !registered.has(key)).sort(),
    tools: live.tools.map(tool => ({ name: tool.name, modules: operationModules(modules, tool.name), input_schema: tool.inputSchema })),
    commands: declared,
  }
}
