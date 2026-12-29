import { join } from "node:path"
import { HERE } from "../hub.mjs"
import { from, NIL } from "../session.mjs"

export default {
  id: "mcp",
  async flows(s, ctx) {
    const fixture = { slug: "parity-fixture", display_name: "Parity fixture", description: "Synthetic MCP server", transport: "stdio", command: "node", args: [join(HERE, "fixtures/mcp-server.mjs")] }
    const server = await s.http("create server", "POST", "/api/catalog/servers", { body: fixture, expect: 201 })
    ctx.server = from(server, data => data.id)
    const path = suffix => side => `/api/catalog/servers/${ctx.server(side)}${suffix}`
    await s.http("probe server", "POST", path("/probe"), { body: {}, expect: 200 })
    await s.http("approve server", "POST", path("/approve"), { body: {} })
    await s.http("update server", "PATCH", path(""), { body: { display_name: "Parity fixture renamed" }, expect: 200 })
    await s.http("read after update", "GET", "/api/catalog/servers", { expect: 200 })
    const other = await s.http("create second server", "POST", "/api/catalog/servers", { body: { slug: "parity-remote", display_name: "Parity remote", transport: "http", url: "http://127.0.0.1:1/mcp", auth: "oauth" }, expect: 201 })
    await s.http("oauth settings", "GET", "/api/oauth/settings")
    await s.http("oauth client", "POST", side => `/api/catalog/servers/${other[side].id}/oauth/client`, { body: { client_id: "parity-client" } })
    await s.http("oauth start unreachable", "POST", side => `/api/catalog/servers/${other[side].id}/oauth/start`, { body: {} })
    await s.http("oauth logout", "POST", side => `/api/catalog/servers/${other[side].id}/oauth/logout`, { body: {} })
    await s.http("oauth callback without state", "GET", "/api/oauth/callback?state=unknown&code=unknown", { expect: 400 })
    await s.http("delete server", "DELETE", side => `/api/catalog/servers/${other[side].id}`, { expect: 204 })
    await s.http("read after delete", "GET", "/api/catalog/servers", { expect: 200 })
    await s.http("restore server", "POST", side => `/api/catalog/servers/${other[side].id}/restore`, { body: {}, expect: 200 })
    await s.http("read after restore", "GET", "/api/catalog/servers", { expect: 200 })
    await s.http("duplicate slug", "POST", "/api/catalog/servers", { body: fixture, expect: 409 })
    await s.http("validation", "POST", "/api/catalog/servers", { body: { slug: "bad", display_name: "Bad", transport: "stdio" }, expect: 422 })
    await s.http("missing server", "PATCH", `/api/catalog/servers/${NIL}`, { body: {}, expect: 404 })
    await s.http("denied without token", "GET", "/api/catalog/servers", { auth: "none", expect: 401 })
    await s.rpc("initialize", "initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "parity", version: "1.0.0" } })
    await s.rpc("tool catalog", "tools/list", {})
    await s.rpc("unknown method", "parity/unknown", {}, { expect: 200 })
    await s.http("MCP event stream", "GET", "/api/memory/mcp", { auth: "mcp", headers: { accept: "text/event-stream" } })
  },
  async reads(s) {
    await s.http("servers", "GET", "/api/catalog/servers", { expect: 200 })
    await s.rpc("tool catalog", "tools/list", {})
  },
  probe: { method: "GET", path: "/api/catalog/servers" },
}
