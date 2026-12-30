/* global setTimeout, structuredClone */
import { ACCEPTED } from "./accepted.mjs"
import { difference, jsonFormat, Normalizer, runWindow } from "./lib.mjs"

const SIDES = ["left", "right"]
export const NIL = "00000000-0000-4000-8000-000000000000"
/** `expect` / `error` of a step whose outcome is not part of what it checks. */
export const ANY = "any"
export const from = (result, pick) => side => pick(result[side])
const MCP_HEADERS = { accept: "application/json, text/event-stream" }

export class ParityError extends Error {}

/** Drives the same step on both hubs, compares the normalized results and records what each step exercised. */
export class Session {
  constructor({ left, right, coverage }) {
    this.hubs = { left, right }
    this.coverage = coverage
    this.window = runWindow()
    this.normalizers = Object.fromEntries(SIDES.map(side => [side, new Normalizer(this.hubs[side])]))
    this.steps = 0
    this.rpcId = 0
    this.scope = "core"
    /** Steps that declare no outcome and failed on the reference. */
    this.unexpected = []
  }

  /** Identity the gateway attaches to memory calls; tools restricted to agents require it. */
  agentMeta(side, conversation = 1, folder = "home") {
    return { "agenthub/agent": { agent_id: this.agentId?.(side) ?? "parity-agent", cli_kind: "claude_code", client: "parity", session_id: `parity-session-000${conversation}`, cwd: `${this.hubs[side].root}/${folder}` } }
  }

  resolve(value, side) {
    return typeof value === "function" ? value(side) : value
  }

  check(label, results) {
    this.captured?.push({ label, ...results })
    const found = difference(results.left, results.right, this.window)
    this.steps += 1
    if (found && !ACCEPTED.some(entry => label.startsWith(`${entry.step} (`) && entry.holds(results.left, results.right))) throw new ParityError(`${this.scope} / ${label}: ${found}`)
  }

  async both(action) {
    const [left, right] = await Promise.all(SIDES.map(side => action(this.hubs[side], side)))
    return { left, right }
  }

  /** A step without `expect` has to succeed on the reference: two equal errors would otherwise pass for parity. */
  expect(label, response, expected) {
    if (expected === ANY) return
    if (expected === undefined) {
      if (response.status >= 400 || response.body?.error || response.body?.result?.isError) this.unexpected.push(`${this.scope} / ${label}: ${response.status} ${JSON.stringify(response.body).slice(0, 220)}`)
      return
    }
    const allowed = [expected].flat()
    if (!allowed.includes(response.status)) throw new ParityError(`${this.scope} / ${label}: reference answered ${response.status}, fixture expects ${allowed.join(" or ")}: ${JSON.stringify(response.body).slice(0, 300)}`)
  }

  async http(label, method, path, { body, auth, expect, headers, mask, timeout } = {}) {
    const raw = await this.both((hub, side) => hub.request(method, this.resolve(path, side), { body: this.resolve(body, side), auth, headers, timeout }))
    this.expect(label, raw.left, expect)
    this.coverage.route(method, this.resolve(path, "left"), raw.left.status, `${this.scope}: ${label}`, raw.left.body)
    const normalized = {}
    for (const side of SIDES) {
      const response = mask ? { ...raw[side], body: mask(structuredClone(raw[side].body)) } : raw[side]
      normalized[side] = this.normalizers[side].response(response)
    }
    this.check(`${label} (${method} ${this.resolve(path, "left")})`, normalized)
    return { left: raw.left.body, right: raw.right.body, status: raw.left.status, normalized }
  }

  async rpc(label, method, params, { auth = "mcp", expect } = {}) {
    const id = ++this.rpcId
    const raw = await this.both((hub, side) => hub.request("POST", "/api/memory/mcp", {
      auth, headers: MCP_HEADERS, body: { jsonrpc: "2.0", id, method, ...(params === undefined ? {} : { params: this.resolve(params, side) }) },
    }))
    this.expect(label, raw.left, expect)
    this.coverage.route("POST", "/api/memory/mcp", raw.left.status, `${this.scope}: ${label}`, raw.left.body)
    const normalized = Object.fromEntries(SIDES.map(side => [side, this.normalizers[side].response(raw[side])]))
    this.check(`${label} (MCP ${method})`, normalized)
    return { left: raw.left.body, right: raw.right.body, normalized }
  }

  /** `tools/call` over MCP. `error` states what the reference must answer; omitted, the call has to succeed. */
  async tool(label, name, args = {}, { error, asAgent, mask, conversation, folder } = {}) {
    const id = ++this.rpcId
    const raw = await this.both((hub, side) => hub.request("POST", "/api/memory/mcp", {
      auth: "mcp", headers: MCP_HEADERS,
      body: { jsonrpc: "2.0", id, method: "tools/call", params: { name, arguments: this.resolve(args, side), ...(asAgent ? { _meta: this.agentMeta(side, conversation, folder) } : {}) } },
    }))
    const failed = Boolean(raw.left.body?.error || raw.left.body?.result?.isError)
    const text = raw.left.body?.result?.content?.[0]?.text ?? JSON.stringify(raw.left.body)
    if (error === undefined) {
      if (failed) this.unexpected.push(`${this.scope} / ${label}: tool ${name}: ${String(text).slice(0, 220)}`)
    } else if (error !== ANY && failed !== error) throw new ParityError(`${this.scope} / ${label}: tool ${name} ${failed ? "failed" : "succeeded"} on the reference: ${String(text).slice(0, 300)}`)
    this.coverage.tool(name, failed, `${this.scope}: ${label}`, text)
    const masked = response => {
      if (!mask || response.body?.result?.isError !== false && response.body?.result?.isError !== undefined) return response
      const copy = structuredClone(response)
      const content = copy.body.result.content[0]
      const parsed = JSON.parse(content.text)
      content.format = jsonFormat(content.text, parsed)
      content.text = JSON.stringify(mask(parsed))
      return copy
    }
    const normalized = {}
    for (const side of SIDES) normalized[side] = this.normalizers[side].response(masked(raw[side]))
    this.check(`${label} (tool ${name})`, normalized)
    const data = side => {
      try { return JSON.parse(raw[side].body.result.content[0].text) } catch { return null }
    }
    return { left: data("left"), right: data("right"), failed, normalized }
  }

  /** Waits, on each hub, for work started by a previous step; nothing is compared while it is moving. */
  async settle(label, path, done) {
    await this.both(async hub => {
      for (let attempt = 0; attempt < 200; attempt += 1) {
        const response = await hub.request("GET", path)
        if (done(response.body)) return
        await new Promise(resolve => setTimeout(resolve, 100))
      }
      throw new ParityError(`${this.scope} / ${label}: the ${hub.label} hub did not settle`)
    })
  }

  /** `operations.call` through the console route: the same operations the tools expose, with the owner as actor. */
  operation(label, operation, input, options) {
    return this.http(label, "POST", "/api/memory/call", { ...options, body: side => ({ operation, input: this.resolve(input, side) }) })
  }

  /** Compares results obtained outside `http` and `tool`, such as command output. */
  same(label, raw) {
    const normalized = Object.fromEntries(SIDES.map(side => [side, this.normalizers[side].value(raw[side])]))
    this.check(label, normalized)
    return normalized
  }
}

