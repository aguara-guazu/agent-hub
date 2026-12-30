// Synthetic servers of the catalog: `stdio <mode>`, or `http`, that prints its port.
import { createServer } from "node:http"
import { basename } from "node:path"
import { createInterface } from "node:readline"

const schema = { type: "object", properties: { a: { type: "string" } } }
const tools = [{ name: "echo", title: "Eco", description: "Repite", inputSchema: schema }, { name: "bare", inputSchema: { type: "object" } }]
const [kind, mode] = process.argv.slice(2)

/** The result of a request, or `{ error }`. */
function answer({ method, params }, mode) {
  if (method === "initialize") {
    const protocolVersion = mode === "old" ? "1999-01-01" : params.protocolVersion
    return { result: { protocolVersion, capabilities: { tools: {} }, serverInfo: { name: "fixture", version: "1" } } }
  }
  const page = Number(params?.cursor ?? 0)
  const numbered = { name: `t${page}`, inputSchema: schema }
  switch (mode) {
    case "pages": return { result: { tools: [numbered], ...(page < 2 ? { nextCursor: String(page + 1) } : {}) } }
    case "endless": return { result: { tools: [numbered], nextCursor: String(page + 1) } }
    case "blank-cursor": return { result: { tools: [numbered], nextCursor: "" } }
    case "refuses": return { error: { code: -32603, message: "No hay lista" } }
    case "changed": return { result: { tools: [{ ...tools[0], description: "Otra cosa" }] } }
    case "none": return { result: { tools: [] } }
    case "key": return { result: { tools: [{ name: process.env.FIXTURE_KEY ?? "missing", inputSchema: schema }] } }
    case "folder": return { result: { tools: [{ name: basename(process.cwd()), inputSchema: schema }] } }
    default: return { result: { tools } }
  }
}

if (kind === "stdio") {
  if (mode === "dies") {
    process.stderr.write("primera\n  \nsegunda\r\napi_key=synthetic-value-of-the-test\nultima\n")
    process.exit(1)
  }
  if (mode === "mute-exit") process.exit(3)
  if (mode === "silent") process.stderr.write("esperando a nadie\n")
  for await (const line of createInterface({ input: process.stdin })) {
    const message = JSON.parse(line)
    if (mode === "silent" || message.id === undefined) continue
    process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id: message.id, ...answer(message, mode) })}\n`)
  }
  process.exit(0)
}

let asked = {}, set = {}, issued = 0
const send = (response, status, body, headers = {}) => {
  response.writeHead(status, { "content-type": "application/json", ...headers }).end(typeof body === "string" ? body : JSON.stringify(body))
}
const server = createServer(async (request, response) => {
  let body = ""
  for await (const chunk of request) body += chunk
  const base = `http://127.0.0.1:${server.address().port}`
  const { pathname, searchParams } = new URL(request.url, base)
  const query = Object.fromEntries(searchParams)
  if (pathname === "/reset") { asked = {}; set = {}; issued = 0; return send(response, 200, {}) }
  if (pathname === "/set") { set = { ...set, ...query }; return send(response, 200, {}) }
  if (pathname === "/asked") { const before = Object.entries(asked).sort(); asked = {}; return send(response, 200, before) }
  if (pathname.startsWith("/.well-known/oauth-protected-resource")) return send(response, 200, { resource: `${base}/account`, authorization_servers: [base] })
  if (pathname === "/.well-known/oauth-authorization-server") {
    return send(response, 200, { issuer: base, authorization_endpoint: `${base}/authorize`, token_endpoint: `${base}/token`,
      ...(set.register === "off" ? {} : { registration_endpoint: `${base}/register` }), response_types_supported: ["code"], code_challenge_methods_supported: ["S256"] })
  }
  if (pathname === "/register") return send(response, 201, { ...JSON.parse(body), client_id: "client-1" })
  if (pathname === "/authorize") return send(response, 200, { code: "code-1", state: query.state })
  if (pathname === "/token") {
    if (set.token === "refused") return send(response, 400, { error: "invalid_grant", error_description: "El código <venció> & \"no\" sirve" })
    issued += 1
    return send(response, 200, { access_token: `access-${issued}`, refresh_token: `refresh-${issued}`, token_type: "Bearer", expires_in: 3600 })
  }
  if (request.method !== "POST") return response.writeHead(405).end()
  const message = JSON.parse(body)
  if (message.method === "initialize") asked[pathname] = (asked[pathname] ?? 0) + 1
  const mode = pathname.slice(1)
  if (mode === "account" && (set.account === "closed" || request.headers.authorization !== `Bearer access-${issued}`)) {
    return send(response, 401, { error: "unauthorized" }, { "www-authenticate": `Bearer resource_metadata="${base}/.well-known/oauth-protected-resource/account"` })
  }
  if (mode === "locked" && request.headers["x-key"] !== "synthetic value") return send(response, 403, { error: "Falta la clave" })
  if (mode === "missing") return send(response, 404, "No está")
  if (mode === "broken") return send(response, 500, "Se rompió")
  if (mode === "refused") return send(response, 401, "")
  if (mode === "page") return response.writeHead(200, { "content-type": "text/html" }).end("<html></html>")
  if (message.id === undefined) return response.writeHead(202).end()
  const reply = JSON.stringify({ jsonrpc: "2.0", id: message.id, ...answer(message, mode === "account" ? set.tools : mode) })
  if (mode === "events") return response.writeHead(200, { "content-type": "text/event-stream" }).end(`event: message\ndata: ${reply}\n\n`)
  return send(response, 200, reply)
})
server.listen(0, "127.0.0.1", () => process.stdout.write(`${server.address().port}\n`))
