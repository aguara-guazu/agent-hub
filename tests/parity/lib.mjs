/* global URL, fetch */
import { createServer } from "node:http"

const VOLATILE_HEADERS = new Set(["connection", "content-length", "date", "keep-alive", "transfer-encoding"])
const IDENTIFIER_KEY = /(^id$|_id$|^id_|token|session_key|secret|nonce|state)$/i
const DATE_KEY = /(^|_)(at|date|time|timestamp|generated|expires|updated|created)(_|$)/i
const PORT_KEY = /(^|_)port$/i
const ISO_DATE = /^\d{4}-\d{2}-\d{2}(?:T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z?)?$/
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i

function alias(value, kind, aliases) {
  if (!aliases.has(kind)) aliases.set(kind, new Map())
  const values = aliases.get(kind)
  if (!values.has(value)) values.set(value, `${kind}-${values.size + 1}`)
  return values.get(value)
}

function normalizeScalar(value, key, aliases) {
  if (typeof value === "string") {
    if (UUID.test(value)) return alias(value, "uuid", aliases)
    if (/^http:\/\/127\.0\.0\.1:\d+/.test(value)) return value.replace(/(http:\/\/127\.0\.0\.1:)(\d+)/, (_match, prefix, port) => `${prefix}${alias(port, "port", aliases)}`)
    if (value.startsWith("file:///") && value.includes("agenthub-parity-")) return alias(value, "isolated-path", aliases)
    if (IDENTIFIER_KEY.test(key) && value.length >= 16) return alias(value, "identifier", aliases)
    if (DATE_KEY.test(key) && ISO_DATE.test(value)) return "<timestamp>"
    if (PORT_KEY.test(key) && /^\d+$/.test(value)) return "<port>"
    return value
  }
  if (typeof value === "number" && PORT_KEY.test(key)) return "<port>"
  return value
}

export function normalizeValue(value, key = "", aliases = new Map()) {
  if (Array.isArray(value)) return value.map(item => normalizeValue(item, key, aliases))
  if (value && typeof value === "object") {
    return Object.fromEntries(Object.keys(value).sort().map(name => [name, normalizeValue(value[name], name, aliases)]))
  }
  return normalizeScalar(value, key, aliases)
}

export function normalizeHeaders(headers = {}) {
  return Object.fromEntries(Object.entries(headers)
    .map(([name, value]) => [name.toLowerCase(), String(value)])
    .filter(([name]) => !VOLATILE_HEADERS.has(name))
    .sort(([left], [right]) => left.localeCompare(right)))
}

export function normalizeResponse(response) {
  return {
    status: response.status,
    headers: normalizeHeaders(response.headers),
    body: normalizeValue(response.body),
  }
}

function difference(left, right, path = "response") {
  if (Object.is(left, right)) return null
  if (Array.isArray(left) && Array.isArray(right)) {
    if (left.length !== right.length) return `${path}.length: ${left.length} !== ${right.length}`
    for (let index = 0; index < left.length; index += 1) {
      const found = difference(left[index], right[index], `${path}[${index}]`)
      if (found) return found
    }
    return null
  }
  if (left && right && typeof left === "object" && typeof right === "object") {
    const keys = [...new Set([...Object.keys(left), ...Object.keys(right)])].sort()
    for (const key of keys) {
      if (!(key in left)) return `${path}.${key}: missing from left`
      if (!(key in right)) return `${path}.${key}: missing from right`
      const found = difference(left[key], right[key], `${path}.${key}`)
      if (found) return found
    }
    return null
  }
  return `${path}: ${JSON.stringify(left)} !== ${JSON.stringify(right)}`
}

export function compareResponses(left, right) {
  const mismatch = difference(normalizeResponse(left), normalizeResponse(right))
  if (mismatch) throw new Error(`parity mismatch: ${mismatch}`)
}

function mutate(body, mutation) {
  if (!body || typeof body !== "object") return body
  if (mutation === "missing-field") {
    const next = { ...body }
    delete next.message
    return next
  }
  if (mutation === "error-text") return { ...body, message: "mutated error text" }
  if (mutation === "array-order") return { ...body, items: Array.isArray(body.items) ? [...body.items].reverse() : body.items }
  return body
}

export async function startMutationProxy({ upstream, mutation }) {
  const server = createServer(async (request, response) => {
    const target = new URL(request.url ?? "/", upstream)
    const upstreamResponse = await fetch(target, { method: request.method, headers: request.headers })
    const contentType = upstreamResponse.headers.get("content-type") ?? ""
    const status = mutation === "status" ? 200 : upstreamResponse.status
    const headers = { "content-type": contentType }
    if (contentType.includes("application/json")) {
      const body = mutate(await upstreamResponse.json(), mutation)
      response.writeHead(status, headers)
      response.end(JSON.stringify(body))
      return
    }
    response.writeHead(status, headers)
    response.end(await upstreamResponse.text())
  })
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve))
  const address = server.address()
  if (!address || typeof address === "string") throw new Error("mutation proxy did not bind a TCP port")
  return { url: `http://127.0.0.1:${address.port}`, close: () => server.close() }
}
