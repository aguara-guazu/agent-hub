/* global Buffer, fetch */
import { createServer } from "node:http"

const HOP_BY_HOP = ["connection", "content-length", "content-encoding", "transfer-encoding", "keep-alive", "host"]

async function read(stream) {
  const chunks = []
  for await (const chunk of stream) chunks.push(chunk)
  return Buffer.concat(chunks)
}

const strip = headers => Object.fromEntries(Object.entries(headers).filter(([name]) => !HOP_BY_HOP.includes(name)))

/** Forwards to `upstream` and rewrites the first response that `mutation.matches`. */
export async function startMutationProxy(upstream, mutation) {
  const state = { applied: 0 }
  const server = createServer(async (incoming, outgoing) => {
    const sent = await read(incoming)
    const response = await fetch(upstream + incoming.url, {
      method: incoming.method, headers: strip(incoming.headers), redirect: "manual",
      ...(sent.length ? { body: sent } : {}),
    })
    if ((response.headers.get("content-type") ?? "").startsWith("text/event-stream")) {
      outgoing.writeHead(response.status, strip(Object.fromEntries(response.headers)))
      await response.body.cancel()
      return outgoing.end()
    }
    let body = await read(response.body ?? [])
    let status = response.status
    let parsed = null
    try { parsed = JSON.parse(body.toString("utf8")) } catch { /* not JSON */ }
    const exchange = { method: incoming.method, url: incoming.url, request: sent.toString("utf8"), status, body: parsed }
    if (!state.applied && parsed !== null && mutation.matches(exchange)) {
      const original = JSON.stringify([status, parsed])
      status = mutation.apply(exchange) ?? status
      if (JSON.stringify([status, exchange.body]) !== original) state.applied += 1
      body = Buffer.from(JSON.stringify(exchange.body))
    }
    outgoing.writeHead(status, strip(Object.fromEntries(response.headers)))
    outgoing.end(body)
  })
  await new Promise(done => server.listen(0, "127.0.0.1", done))
  return { url: `http://127.0.0.1:${server.address().port}`, state, close: () => new Promise(done => { server.closeAllConnections(); server.close(done) }) }
}

const call = (exchange, name) => exchange.url === "/api/memory/mcp" && exchange.request.includes(`"name":"${name}"`)
const listing = exchange => exchange.url === "/api/memory/mcp" && exchange.request.includes("\"tools/list\"")
const result = exchange => exchange.body.result.content[0]

export const MUTATIONS = [
  { name: "HTTP missing field", suite: "skills", matches: x => x.method === "POST" && x.url === "/api/catalog/skills", apply: x => { delete x.body.description } },
  { name: "HTTP status code", suite: "skills", matches: x => x.method === "PATCH" && x.url.startsWith("/api/catalog/skills/"), apply: () => 203 },
  { name: "HTTP error text", suite: "skills", matches: x => x.status === 409 && x.url === "/api/catalog/skills", apply: x => { x.body.detail = `${x.body.detail} ` } },
  { name: "HTTP array order", suite: "skills", matches: x => x.method === "GET" && x.url === "/api/catalog/skills" && x.body?.length > 1, apply: x => { x.body.reverse() } },
  { name: "MCP missing schema field", suite: "mcp", matches: listing, apply: x => { delete x.body.result.tools.find(tool => tool.inputSchema.required?.length).inputSchema.required } },
  { name: "MCP tool order", suite: "mcp", matches: listing, apply: x => { x.body.result.tools.reverse() } },
  { name: "MCP missing domain field", suite: "memory", matches: x => call(x, "get_entity"), apply: x => { const data = JSON.parse(result(x).text); delete data[Object.keys(data)[0]]; result(x).text = JSON.stringify(data) } },
  { name: "MCP error text", suite: "memory", matches: x => x.body?.result?.isError === true && x.url === "/api/memory/mcp", apply: x => { result(x).text = `${result(x).text} ` } },
  { name: "MCP status code", suite: "memory", matches: x => call(x, "save_task"), apply: () => 202 },
]
