// Streamable HTTP servers on loopback built on the SDK that 1.0.1 ships. Prints its ports.
import http from "node:http"
import { randomUUID } from "node:crypto"
import { pathToFileURL } from "node:url"

const sdk = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/node_modules/@modelcontextprotocol/sdk/dist/esm/${path}`).href)
const { Server } = await sdk("server/index.js")
const { StreamableHTTPServerTransport } = await sdk("server/streamableHttp.js")
const { CallToolRequestSchema, ListToolsRequestSchema } = await sdk("types.js")

const listen = (handler) => new Promise((resolve) => {
  const server = http.createServer(handler)
  server.listen(0, "127.0.0.1", () => resolve(server.address().port))
})

const build = (transport) => {
  const server = new Server({ name: "fixture", version: "1" }, { capabilities: { tools: {} } })
  server.setRequestHandler(ListToolsRequestSchema, async () => ({ tools: [{ name: "headers", inputSchema: { type: "object" } }] }))
  server.setRequestHandler(CallToolRequestSchema, async (_request, extra) => ({
    content: [{ type: "text", text: JSON.stringify([extra.requestInfo.headers["x-key"], extra.requestInfo.headers["mcp-protocol-version"]]) }],
  }))
  return server.connect(transport).then(() => transport)
}

const sessions = new Map()
const serve = (json) => async (request, response) => {
  let transport = sessions.get(request.headers["mcp-session-id"])
  if (!transport) {
    transport = new StreamableHTTPServerTransport({ sessionIdGenerator: randomUUID, enableJsonResponse: json, onsessioninitialized: (id) => sessions.set(id, transport) })
    await build(transport)
  }
  await transport.handleRequest(request, response)
}

const json = await listen(serve(true))
const stream = await listen(serve(false))
// Refuses the first request as a draining core does, and redirects to another origin.
let drained = false
const draining = await listen((request, response) => {
  if (!drained) {
    drained = true
    response.writeHead(503, { "x-agenthub-draining": "1" })
    return response.end()
  }
  return serve(true)(request, response)
})
const echo = await listen((request, response) => response.end(JSON.stringify([request.headers.authorization ?? null, request.headers["x-key"] ?? null])))
const redirect = await listen((_request, response) => {
  response.writeHead(307, { location: `http://127.0.0.1:${echo}/` })
  response.end()
})
process.stdout.write(`${JSON.stringify([json, stream, draining, redirect])}\n`)
process.stdin.on("end", () => process.exit(0))
process.stdin.resume()
