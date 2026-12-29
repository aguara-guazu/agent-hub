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

/**
 * Routes a hub registers, one "METHOD /path" line each in $PARITY_ROUTE_LOG. A Node hub gets them from the
 * preload; any other implementation has to write the file itself when the variable is set.
 */
async function registeredRoutes(workspace, label, hubCommands) {
  const root = await prepareSandbox(join(workspace, `inventory-${label}`))
  const log = join(root, "routes.log")
  const hub = new Hub({
    label: `inventory ${label}`, root, port: await freePort(), commands: hubCommands,
    env: { NODE_OPTIONS: `--import=${pathToFileURL(join(HERE, "route-hook.mjs")).href}`, PARITY_ROUTE_LOG: log },
  })
  try {
    await hub.start()
    const tools = await hub.request("POST", "/api/memory/mcp", { auth: "mcp", headers: { accept: "application/json, text/event-stream" }, body: { jsonrpc: "2.0", id: 1, method: "tools/list" } })
    const written = await readFile(log, "utf8").catch(() => { throw new Error(`the ${label} hub wrote no route log (PARITY_ROUTE_LOG)`) })
    return { lines: [...new Set(written.trim().split("\n"))], tools: tools.body.result.tools }
  } finally {
    await hub.stop()
    await rm(root, { recursive: true, force: true })
  }
}

/** Methods no client sends, plus the ones routers add by themselves. */
const UNCOMPARED = ["HEAD", "OPTIONS", "TRACE", "QUERY"]

/** Parameter names and syntax (`:id`, `{id}`, `{*rest}`) differ between routers. */
const shape = line => {
  const [method, path] = line.split(" ")
  return `${method} ${path.replace(/\{\*[^}]*\}/g, "*").replace(/:[A-Za-z_]\w*|\{[^}]*\}/g, ":_")}`
}

export function routeDifferences(left, right) {
  const only = (these, those) => {
    const known = new Set(those.map(shape))
    return these.filter(line => !UNCOMPARED.includes(line.split(" ")[0]) && !known.has(shape(line))).sort()
  }
  return { only_left: only(left, right), only_right: only(right, left) }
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

/** `left` is the reference the inventory describes; `right`, when given, must register the same routes. */
export async function buildInventory(workspace, { left = DEFAULT_COMMANDS, right = null } = {}) {
  const [modules, source, live, other, declared] = await Promise.all([
    declaredModules(), sourceRoutes(ROOT), registeredRoutes(workspace, "left", left),
    right ? registeredRoutes(workspace, "right", right) : null, commands(ROOT),
  ])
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
    route_differences: other ? routeDifferences(live.lines, other.lines) : null,
  }
}
