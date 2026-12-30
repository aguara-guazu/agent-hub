// Synthetic resource and authorization servers on loopback, with rotating refresh tokens.
import { createHash } from "node:crypto"
import { createServer } from "node:http"

let config = { authServer: "same", tokenError: null, delayMs: 0, oidc: false, methods: ["none"], redirectStatus: 307 }
let log = []
let issued = 0
let current = null
const codes = new Map()
// With `tagged`, everything a server issues names its port, and a server that receives what
// another one issued records it.
const rotating = new Map()
const violations = []
let serial = 0
const ports = []

const resource = () => `http://127.0.0.1:${ports[0]}`
const issuer = () => ({
  same: resource(),
  port: `http://127.0.0.1:${ports[1]}`,
  host: `http://localhost:${ports[1]}`,
  redirect: resource(),
})[config.authServer]

function send(response, status, body, headers = {}) {
  response.writeHead(status, { "content-type": "application/json", ...headers })
  response.end(body === undefined ? "" : JSON.stringify(body))
}

function tokens() {
  issued += 1
  current = `refresh-${issued}`
  return { access_token: `access-${issued}`, token_type: "Bearer", expires_in: "3600", refresh_token: current, scope: "read", extra: true }
}

async function handle(request, response) {
  let body = ""
  for await (const chunk of request) body += chunk
  const url = new URL(request.url, "http://localhost")
  if (url.pathname === "/__config") {
    config = { ...config, ...JSON.parse(body) }
    log = []
    if (JSON.parse(body).reset) {
      issued = 0
      codes.clear()
    }
    return send(response, 200, {})
  }
  if (url.pathname === "/__log") return send(response, 200, log)
  if (url.pathname === "/__violations") return send(response, 200, violations)
  const at = request.headers.host.split(":")[1]
  if (config.tagged) {
    const form = new URLSearchParams(body)
    const basic = Buffer.from((request.headers.authorization ?? "").replace(/^Basic /, ""), "base64").toString()
    for (const value of [form.get("refresh_token"), form.get("code"), form.get("client_secret"), form.get("client_id"), basic]) {
      for (const tag of (value ?? "").matchAll(/at(\d+)x/g)) {
        if (tag[1] !== at) violations.push({ at, path: url.pathname, value })
      }
    }
  }
  log.push({
    method: request.method,
    host: request.headers.host.split(":")[0],
    port: ports.indexOf(Number(request.headers.host.split(":")[1])),
    path: url.pathname,
    key: request.headers["x-key"] ?? null,
    authorization: request.headers.authorization ?? null,
    body,
  })
  if (config.slow && url.pathname.includes(config.slow)) {
    await new Promise((done) => setTimeout(done, 5_000))
  }
  if (url.pathname.startsWith("/.well-known/oauth-protected-resource")) {
    return send(response, 200, { resource: `${resource()}/mcp`, authorization_servers: [issuer()], scopes_supported: ["read"] })
  }
  const wellKnown = config.oidc ? "/.well-known/openid-configuration" : "/.well-known/oauth-authorization-server"
  if (url.pathname === wellKnown) {
    const base = issuer()
    const at = config.authServer === "redirect" ? "/moved" : ""
    return send(response, 200, {
      issuer: base,
      authorization_endpoint: `${base}/authorize?keep=1`,
      token_endpoint: `${base}${at}/token`,
      registration_endpoint: `${base}${at}/register`,
      response_types_supported: ["code"],
      code_challenge_methods_supported: ["S256"],
      token_endpoint_auth_methods_supported: config.methods,
      ...(config.oidc ? { jwks_uri: `${base}/jwks`, subject_types_supported: ["public"], id_token_signing_alg_values_supported: ["RS256"] } : {}),
    })
  }
  if (url.pathname.startsWith("/moved/")) {
    return send(response, config.redirectStatus, undefined, { location: `http://localhost:${ports[1]}${url.pathname.slice(6)}?leak=hidden` })
  }
  if (config.tagged && url.pathname === "/register") {
    serial += 1
    return send(response, 201, { ...JSON.parse(body), client_id: `client-at${at}x-${serial}`, client_secret: `secret-at${at}x-${serial}` })
  }
  if (config.tagged && url.pathname === "/authorize") {
    serial += 1
    const code = `code-at${at}x-${serial}`
    codes.set(code, url.searchParams.get("code_challenge"))
    return send(response, 200, { code, state: url.searchParams.get("state") })
  }
  if (config.tagged && url.pathname === "/token") {
    const form = new URLSearchParams(body)
    await new Promise((done) => setTimeout(done, config.delayMs))
    const issue = () => {
      serial += 1
      rotating.set(`refresh-at${at}x-${serial}`, at)
      return { access_token: `access-at${at}x-${serial}`, token_type: "Bearer", expires_in: 3600, refresh_token: `refresh-at${at}x-${serial}` }
    }
    if (form.get("grant_type") === "authorization_code") {
      const challenge = createHash("sha256").update(form.get("code_verifier") ?? "").digest("base64url")
      if (codes.get(form.get("code")) !== challenge) return send(response, 400, { error: "invalid_grant" })
      return send(response, 200, issue())
    }
    if (rotating.get(form.get("refresh_token")) !== at) return send(response, 400, { error: "invalid_grant" })
    rotating.delete(form.get("refresh_token"))
    return send(response, 200, issue())
  }
  if (url.pathname === "/register") {
    const secret = config.methods[0] === "none" ? {} : { client_secret: "synthetic secret+1" }
    return send(response, 201, { unknown: 1, client_id_issued_at: 7, client_id: "client-1", ...secret, ...JSON.parse(body) })
  }
  if (url.pathname === "/authorize") {
    const code = `code-${codes.size + 1}`
    codes.set(code, url.searchParams.get("code_challenge"))
    return send(response, 200, { code })
  }
  if (url.pathname === "/token") {
    const form = new URLSearchParams(body)
    await new Promise((done) => setTimeout(done, config.delayMs))
    if (config.tokenError === "html" || config.tokenError === "html502") {
      response.writeHead(config.tokenError === "html" ? 200 : 502, { "content-type": "text/html" })
      return response.end("<html>unavailable</html>")
    }
    if (config.tokenError === 500) return send(response, 500, { error: "server_error" })
    if (config.tokenError) return send(response, 400, { error: config.tokenError, error_description: `refused ${form.get("refresh_token")}` })
    if (form.get("grant_type") === "authorization_code") {
      const challenge = createHash("sha256").update(form.get("code_verifier") ?? "").digest("base64url")
      if (codes.get(form.get("code")) !== challenge) return send(response, 400, { error: "invalid_grant" })
      return send(response, 200, tokens())
    }
    if (form.get("refresh_token") !== current) return send(response, 400, { error: "invalid_grant" })
    return send(response, 200, tokens())
  }
  send(response, 404, {})
}

for (let index = 0; index < 2; index += 1) {
  const server = createServer(handle)
  await new Promise((done) => server.listen(0, "127.0.0.1", done))
  ports.push(server.address().port)
}
process.stdout.write(`${JSON.stringify(ports)}\n`)
process.stdin.on("end", () => process.exit(0))
process.stdin.resume()
