import { readdir, readFile } from "node:fs/promises"
import { join, relative } from "node:path"

const QUOTED = /["']([^"']+)["']/g

async function files(root) {
  const entries = await readdir(root, { withFileTypes: true })
  const nested = await Promise.all(entries.map(async entry => {
    const path = join(root, entry.name)
    return entry.isDirectory() ? files(path) : [path]
  }))
  return nested.flat()
}

function strings(source) {
  return [...source.matchAll(QUOTED)].map(match => match[1])
}

function propertyStrings(source, property) {
  const match = source.match(new RegExp(`${property}\\s*:\\s*\\[([\\s\\S]*?)\\]`, "m"))
  return match ? strings(match[1]) : []
}

function ownerForPath(path, modules) {
  const matches = modules.filter(module => module.routes.some(prefix => path === prefix || path.startsWith(prefix + "/")))
  return matches.length ? matches.map(module => module.id).sort() : ["core"]
}

function ownerForOperation(name, modules) {
  const matches = modules.filter(module => module.operations.includes(name) || module.operationPrefixes.some(prefix => name.startsWith(prefix)))
  return matches.length ? matches.map(module => module.id).sort() : ["system"]
}

export async function sourceInventory(root) {
  const moduleDirectory = join(root, "packages/shared/src/modules")
  const moduleFiles = (await files(moduleDirectory)).filter(path => path.endsWith(".ts") && !path.endsWith("definition.ts") && !path.endsWith("index.ts"))
  const modules = []
  for (const path of moduleFiles) {
    const source = await readFile(path, "utf8")
    const id = source.match(/\bid:\s*["']([^"']+)["']/)?.[1]
    if (!id) continue
    modules.push({ id, routes: propertyStrings(source, "routes"), operations: propertyStrings(source, "operations"), operationPrefixes: propertyStrings(source, "operationPrefixes") })
  }
  modules.sort((left, right) => left.id.localeCompare(right.id))

  const packageFiles = (await files(join(root, "packages"))).filter(path => path.endsWith("routes.ts"))
  const routes = []
  for (const path of packageFiles) {
    const source = await readFile(path, "utf8")
    for (const match of source.matchAll(/\b(?:app|fastify|scope)\.(get|post|put|patch|delete|all)\(\s*["'](\/api\/[^"']+)["']/g)) {
      routes.push({ method: match[1].toUpperCase(), path: match[2], owners: ownerForPath(match[2], modules), source: relative(root, path) })
    }
  }
  routes.sort((left, right) => `${left.path}:${left.method}`.localeCompare(`${right.path}:${right.method}`))

  const packageJson = JSON.parse(await readFile(join(root, "package.json"), "utf8"))
  const commandFiles = (await files(join(root, "packages"))).filter(path => /\/src\/.*cli.*\.ts$/.test(path) || /\/src\/cli\.ts$/.test(path))
  const commands = [
    ...Object.entries(packageJson.scripts ?? {}).map(([name, command]) => ({ name: `npm run ${name}`, command, source: "package.json" })),
    ...commandFiles.map(path => ({ name: relative(root, path), command: "node <compiled entry>", source: relative(root, path) })),
  ].sort((left, right) => left.name.localeCompare(right.name))

  return { generated_from: "source", modules, routes, commands, ownerForOperation: name => ownerForOperation(name, modules) }
}

export async function liveMcpInventory(request, source) {
  const response = await request("/api/catalog/servers")
  if (response.status !== 200 || !Array.isArray(response.body)) throw new Error(`cannot obtain public MCP catalog: HTTP ${response.status}`)
  const tools = response.body.flatMap(server => (server.tools ?? []).map(tool => ({
    server: server.slug,
    name: tool.name,
    input_schema: tool.input_schema ?? tool.inputSchema ?? null,
    owners: source.ownerForOperation(tool.name),
  }))).sort((left, right) => left.name.localeCompare(right.name))
  return tools
}
