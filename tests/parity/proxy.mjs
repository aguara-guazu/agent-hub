/* global Buffer, fetch, structuredClone */
import { readdirSync } from "node:fs"
import { chmod, readFile, writeFile, readdir } from "node:fs/promises"
import { createServer } from "node:http"
import { join } from "node:path"
import { DatabaseSync } from "node:sqlite"
import { jsonFormat } from "./lib.mjs"
import { firstEvent, storedZip, zipEntries } from "./payload.mjs"

const HOP_BY_HOP = ["connection", "content-length", "content-encoding", "transfer-encoding", "keep-alive", "host"]

async function read(stream) {
  const chunks = []
  for await (const chunk of stream) chunks.push(chunk)
  return Buffer.concat(chunks)
}

const strip = headers => Object.fromEntries(Object.entries(headers).filter(([name]) => !HOP_BY_HOP.includes(name)))

/**
 * Forwards to `upstream` and rewrites the first response that `mutation.matches`, or every one with `all`.
 * Without `apply` it only forwards.
 */
export async function startMutationProxy(upstream, mutation) {
  const state = { applied: 0 }
  const server = createServer(async (incoming, outgoing) => {
    const sent = await read(incoming)
    const response = await fetch(upstream + incoming.url, {
      method: incoming.method, headers: strip(incoming.headers), redirect: "manual",
      ...(sent.length ? { body: sent } : {}),
    })
    const type = response.headers.get("content-type") ?? ""
    const exchange = { method: incoming.method, url: incoming.url, request: sent.toString("utf8"), status: response.status, type, body: null }
    if (type.startsWith("text/event-stream")) exchange.event = await firstEvent(response.body)
    else exchange.bytes = await read(response.body ?? [])
    try { exchange.body = JSON.parse(exchange.bytes.toString("utf8")) } catch { /* not JSON */ }
    let status = response.status
    if (mutation.apply && (mutation.all || !state.applied) && mutation.matches(exchange)) {
      const snapshot = () => JSON.stringify([status, exchange.body, exchange.event, exchange.bytes?.toString("base64")])
      const original = snapshot()
      const changed = exchange.bytes
      status = mutation.apply(exchange) ?? status
      if (exchange.body !== null && exchange.bytes === changed) exchange.bytes = Buffer.from(JSON.stringify(exchange.body))
      if (snapshot() !== original) state.applied += 1
    }
    outgoing.writeHead(status, strip(Object.fromEntries(response.headers)))
    outgoing.end(exchange.bytes ?? (exchange.event ? `${exchange.event.join("\n")}\n\n` : ""))
  })
  await new Promise(done => server.listen(0, "127.0.0.1", done))
  return { url: `http://127.0.0.1:${server.address().port}`, state, close: () => new Promise(done => { server.closeAllConnections(); server.close(done) }) }
}

const call = (exchange, name) => exchange.url === "/api/memory/mcp" && exchange.request.includes(`"name":"${name}"`)
const listing = exchange => exchange.url === "/api/memory/mcp" && exchange.request.includes("\"tools/list\"")
const result = exchange => exchange.body.result.content[0]

/** Changes the first field `pick` accepts, in the body or in the JSON an MCP result carries. */
function rewrite(body, pick) {
  const walk = node => Boolean(node) && typeof node === "object" && Object.entries(node).some(([key, value]) => {
    const next = pick(key, value)
    if (next === undefined) return walk(value)
    node[key] = next
    return true
  })
  const content = body?.result?.content?.[0]
  if (typeof content?.text === "string" && /^\s*[[{]/.test(content.text)) {
    const inner = JSON.parse(content.text)
    const indent = jsonFormat(content.text, inner) === "indent 2" ? 2 : 0
    if (walk(inner)) {
      content.text = JSON.stringify(inner, null, indent)
      return true
    }
  }
  return walk(body)
}

/** A mutation of one field; `failure` is what the suite has to report. */
const field = (name, suites, failure, pick) => ({
  name, suites, failure, matches: x => x.body !== null && rewrite(structuredClone(x.body), pick), apply: x => { rewrite(x.body, pick) },
})
const shifted = (value, hours) => new Date(Date.parse(value) + hours * 3_600_000).toISOString()
const zoned = value => typeof value === "string" && value.endsWith("Z")

/** A file a CLI command left in the sandbox of the candidate hub. */
const file = (name, change, failure) => ({
  name, suites: ["memory", "mcp", "agents", "commands"], failure,
  tamper: async (root, label) => {
    if (label !== "files after sync") return false
    await change(join(root, "home/cli/.claude.json"))
    return true
  },
})

/** The database of the hub that has `table`. */
function holding(root, table) {
  const found = readdirSync(join(root, "state"), { recursive: true }).filter(name => /\.(db|sqlite)$/.test(name)).find(name => {
    const db = new DatabaseSync(join(root, "state", name), { readOnly: true })
    try { return Boolean(db.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?").get(table)) } finally { db.close() }
  })
  if (!found) throw new Error(`no database under ${root} has the table ${table}`)
  return join(root, "state", found)
}

export const MUTATIONS = [
  field("time: fixed instant three hours off", ["memory"], /occurred_at/, (key, value) => key === "occurred_at" && zoned(value) ? shifted(value, -3) : undefined),
  field("time: run instant replaced by 1970", ["memory"], /(created|updated)_at/, (key, value) => /^(created|updated)_at$/.test(key) && zoned(value) ? "1970-01-01T00:00:00.000Z" : undefined),
  field("time: next run five hours off", ["memory", "schedules"], /next_(run_)?at|next_run/, (key, value) => /^(next_run_at|next_at|next_run)$/.test(key) && zoned(value) ? shifted(value, 5) : undefined),
  field("type: epoch milliseconds as text", ["memory", "mcp", "agents"], /(At|_at|_ms)\b/, (key, value) => /(At|_at|_ms)$/.test(key) && typeof value === "number" && value > 1.6e12 ? String(value) : undefined),
  field("type: duration as negative text", ["memory", "mcp", "agents", "core"], /duration_ms|elapsed_ms/, (key, value) => /^(duration_ms|elapsed_ms)$/.test(key) && typeof value === "number" ? "-1" : undefined),
  field("value: hash of another form", ["memory", "mcp", "agents", "core"], /_hash/, (key, value) => /_hash$/.test(key) && typeof value === "string" && value ? `x${value.slice(0, 8)}` : undefined),
  field("value: identifier in upper case", ["memory"], /upper/, (key, value) => key === "id" && typeof value === "string" && /^[0-9a-f-]{36}$/.test(value) ? value.toUpperCase() : undefined),
  { name: "format: MCP text indented by four", suites: ["memory"], failure: /<format>/, matches: x => x.body?.result?.content?.[0]?.text?.startsWith("{"),
    apply: x => { const content = x.body.result.content[0]; content.text = JSON.stringify(JSON.parse(content.text), null, 4) } },
  { name: "stream: first event replaced", suites: ["mcp"], failure: /<event-stream>/, matches: x => x.type.startsWith("text/event-stream"), apply: x => { x.event = ["data: broken"] } },
  { name: "archive: entry content changed", suites: ["skills"], failure: /zip/, all: true, matches: x => x.type.includes("zip"),
    apply: x => { x.bytes = storedZip(zipEntries(x.bytes).map(entry => ({ ...entry, content: `${entry.content} ` }))) } },
  file("file: value changed after sync", async path => {
    const config = JSON.parse(await readFile(path, "utf8"))
    config.mcpServers.hub.parity = true
    await writeFile(path, `${JSON.stringify(config, null, 2)}\n`)
  }, /files after sync/),
  file("file: permissions changed after sync", path => chmod(path, 0o755), /\.mode/),
  // A table without triggers: those of the memory database call functions only the Hub registers.
  { name: "launcher: argument after it changed", suites: ["memory", "mcp", "agents", "commands"], failure: /files after sync/, tamper: async (root, label) => {
    if (label !== "files after sync") return false
    const path = join(root, "home/cli/.claude.json")
    const config = JSON.parse(await readFile(path, "utf8"))
    config.mcpServers.hub.args.push("--parity")
    await writeFile(path, `${JSON.stringify(config, null, 2)}\n`)
    return true
  } },
  // The same daemon started from another directory has to pass: only its launcher differs.
  { name: "control: daemon installed elsewhere", suites: ["memory", "mcp", "agents", "commands"], control: true, state: true, daemonElsewhere: true },
  // What a candidate that hashes the daemon token in another way finds in the data of 1.0.x.
  { name: "cross: daemon token hash of another value", suites: ["memory"], failure: /reads .* data, opened: daemon with its token/, cross: root => {
    const db = new DatabaseSync(join(root, "state/hub.db"))
    try { db.exec("UPDATE api_tokens SET token_hash = substr(token_hash,2) || substr(token_hash,1,1)") } finally { db.close() }
  } },
  { name: "restore: originals overwritten", suites: ["memory"], failure: /restore \/ after restart/, restore: true, tamper: async (root, label) => {
    if (label !== "restore") return false
    const directory = join(root, "state/memory/originals")
    const names = await readdir(directory)
    await Promise.all(names.map(name => writeFile(join(directory, name), "{}")))
    return names.length > 0
  } },
  { name: "presence: another agent announced", suites: ["memory", "mcp", "agents", "sharing"], failure: /table interhub_events/, database: root => {
    const db = new DatabaseSync(holding(root, "interhub_events"))
    try {
      db.exec(`UPDATE interhub_events SET envelope = json_set(envelope,
        '$.payload.presence.state', 'unknown', '$.payload.presence.session.label', 'mal',
        '$.payload.presence.session.cli_kind', 'kiro', '$.payload.presence.session.role', 'member')
        WHERE json_extract(envelope,'$.kind') = 'presence'`)
    } finally { db.close() }
  } },
  { name: "database: stored row changed", suites: ["memory"], failure: /hub\.db table users/, database: root => {
    const db = new DatabaseSync(join(root, "state/hub.db"))
    try { db.exec("UPDATE users SET email = 'changed@parity.invalid'") } finally { db.close() }
  } },
  { name: "accepted step: another difference", suites: ["memory"], failure: /nested beyond 1000/, matches: x => x.request.includes("[[[[[[[[[[[[[[[["),
    apply: x => { x.body.result.content[0].text = "another error" } },

  { name: "HTTP missing field", suites: ["skills"], failure: /./, matches: x => x.method === "POST" && x.url === "/api/catalog/skills", apply: x => { delete x.body.description } },
  { name: "HTTP status code", suites: ["skills"], failure: /./, matches: x => x.method === "PATCH" && x.url.startsWith("/api/catalog/skills/"), apply: () => 203 },
  { name: "HTTP error text", suites: ["skills"], failure: /./, matches: x => x.status === 409 && x.url === "/api/catalog/skills", apply: x => { x.body.detail = `${x.body.detail} ` } },
  { name: "HTTP array order", suites: ["skills"], failure: /./, matches: x => x.method === "GET" && x.url === "/api/catalog/skills" && x.body?.length > 1, apply: x => { x.body.reverse() } },
  { name: "MCP missing schema field", suites: ["mcp"], failure: /./, matches: listing, apply: x => { delete x.body.result.tools.find(tool => tool.inputSchema.required?.length).inputSchema.required } },
  { name: "MCP tool order", suites: ["mcp"], failure: /./, matches: listing, apply: x => { x.body.result.tools.reverse() } },
  { name: "MCP missing domain field", suites: ["memory"], failure: /./, matches: x => call(x, "get_entity"), apply: x => { const data = JSON.parse(result(x).text); delete data[Object.keys(data)[0]]; result(x).text = JSON.stringify(data) } },
  { name: "MCP error text", suites: ["memory"], failure: /./, matches: x => x.body?.result?.isError === true && x.url === "/api/memory/mcp", apply: x => { result(x).text = `${result(x).text} ` } },
  { name: "MCP status code", suites: ["memory"], failure: /./, matches: x => call(x, "save_task"), apply: () => 202 },
  // Controls: with nothing altered, neither the proxy nor the state comparison may report a difference.
  { name: "control: forwarded through the proxy", suites: ["memory", "mcp", "agents", "skills", "schedules"], control: true },
  { name: "control: client files and databases", suites: ["memory", "mcp", "agents", "commands"], control: true, state: true },
]
