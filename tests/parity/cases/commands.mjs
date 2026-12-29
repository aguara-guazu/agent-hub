import { mkdir, writeFile } from "node:fs/promises"
import { join } from "node:path"
import { ANY } from "../session.mjs"
import { homeFiles } from "../state.mjs"

const exposed = (snapshot, name) => snapshot.servers.flatMap(server => server.tools).find(tool => tool.name === name)?.exposed_name ?? name

const SIDES = ["left", "right"]
const HOOK_EVENT = JSON.stringify({ hook_event_name: "PreToolUse", session_id: "parity-session", cwd: "/parity", tool_name: "Bash", tool_input: { command: "true" } })

async function command(s, name, label, args, options = {}) {
  const raw = await s.both((hub, side) => hub.run(options.kind ?? "daemon", typeof args === "function" ? args(side) : args, options))
  s.coverage.command(name, raw.left.exit === 0, `${s.scope}: ${label}`)
  const failure = `commands / ${label}: reference exit ${raw.left.exit}: ${raw.left.stderr.slice(-300)}`
  if (options.expect === undefined) {
    if (raw.left.exit !== 0) s.unexpected.push(failure)
  } else if (options.expect !== ANY && raw.left.exit !== options.expect) throw new Error(failure)
  s.same(label, raw)
  return raw
}

/** Compares what the CLI commands left under HOME, contents and modes included. */
async function files(s, label) {
  await s.tamper?.(s.hubs.right.root, label)
  s.same(label, await s.both(hub => homeFiles(hub.root)))
}

export default {
  id: "commands",
  async flows(s, ctx) {
    for (const side of SIDES) {
      const home = join(s.hubs[side].root, "home/cli")
      await mkdir(join(home, ".codex"), { recursive: true })
      await writeFile(join(home, ".claude.json"), "{}\n")
      await writeFile(join(home, ".codex/config.toml"), "")
    }
    const place = side => ["--home", join(s.hubs[side].root, "home/cli"), "--state-dir", join(s.hubs[side].root, "home/cli-state")]
    const at = side => [...place(side), "--url", s.hubs[side].base]
    await command(s, "agenthub status", "status before enroll", side => ["status", ...place(side)])
    await command(s, "agenthub enroll", "enroll without credentials", side => ["enroll", ...at(side)], { expect: 1 })
    const issued = await s.http("token for the CLI machine", "POST", "/api/machines/enroll", { body: { hostname: "parity-cli" }, expect: 200 })
    for (const side of SIDES) s.hubs[side].daemonToken = issued[side].token
    await command(s, "agenthub enroll", "enroll", side => ["enroll", ...at(side), "--token", issued[side].token, "--hostname", "parity-cli"], { expect: 0 })
    await files(s, "files after enroll")
    const machines = await s.both(hub => hub.request("GET", "/api/machines"))
    const agent = side => {
      const list = machines[side].body.machines ?? machines[side].body
      return list.find(machine => machine.hostname === "parity-cli").agents.find(item => item.cli_kind === "claude_code").id
    }
    await s.http("assign fixture to CLI agent", "PUT", "/api/policy/rules", { body: side => ({ scope: "client", scope_id: agent(side), resource_type: "mcp_server", resource_id: ctx.server(side), state: "on", reason: "parity" }), expect: [200, 201, 204] })
    await command(s, "agenthub plan", "plan", side => ["plan", ...at(side)])
    await command(s, "agenthub sync", "sync once", side => ["sync", ...at(side), "--once"], { expect: 0 })
    await files(s, "files after sync")
    await command(s, "agenthub status", "status after sync", side => ["status", ...place(side)], { expect: 0 })
    const policy = await s.both((hub, side) => hub.request("GET", `/api/sync/snapshot/${agent(side)}`, { auth: "daemon" }))
    const names = Object.fromEntries(SIDES.map(side => [side, Object.fromEntries(["echo", "fail"].map(name => [name, exposed(policy[side].body, name)]))]))
    await command(s, "agenthub why", "why allowed tool", side => ["why", `mcp__hub__${names[side].echo}`, ...at(side)])
    await command(s, "agenthub why", "why unknown tool", side => ["why", "mcp__hub__nothing", ...at(side)])
    await command(s, "agenthub hook-event", "hook event", side => ["gateway", ...place(side), "--agent", agent(side), "--hook-event", "PreToolUse"], { input: HOOK_EVENT })
    const session = side => [
      { jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "parity", version: "1.0.0" } } },
      { jsonrpc: "2.0", method: "notifications/initialized" },
      { jsonrpc: "2.0", id: 2, method: "tools/list", params: {} },
      { jsonrpc: "2.0", id: 3, method: "tools/call", params: { name: names[side].echo, arguments: { text: "through the gateway" } } },
      { jsonrpc: "2.0", id: 4, method: "tools/call", params: { name: names[side].fail, arguments: {} } },
      { jsonrpc: "2.0", id: 5, method: "tools/call", params: { name: "parity-fixture_missing", arguments: {} } },
    ]
    for (const [kind, name, args] of [
      ["daemon", "agenthub gateway", side => ["gateway", ...place(side), "--agent", agent(side)]],
      ["gateway", "agenthub-gateway", side => ["--agent", agent(side)]],
    ]) {
      const replies = await s.both(async (hub, side) => {
        const snapshot = join(hub.root, "home/cli-state/parity-snapshot.json")
        const current = await hub.request("GET", `/api/policy/snapshot/${agent(side)}`, { auth: "daemon" })
        const daemon = await hub.request("GET", `/api/sync/snapshot/${agent(side)}`, { auth: "daemon" })
        await writeFile(snapshot, JSON.stringify(current.status === 200 ? current.body : daemon.body))
        return hub.stdio(kind, args(side), session(side), { env: { AGENTHUB_GATEWAY_SNAPSHOT: snapshot } })
      })
      const echoed = replies.left[2].result?.content?.[0]?.text
      if (echoed !== "through the gateway") throw new Error(`commands / ${name}: the reference did not reach the fixture server: ${JSON.stringify(replies.left[2]).slice(0, 300)}`)
      s.coverage.command(name, true, `${s.scope}: stdio MCP session`)
      s.same(`${name} stdio session`, replies)
    }
    await s.http("deny fixture for CLI agent", "PUT", "/api/policy/rules", { body: side => ({ scope: "client", scope_id: agent(side), resource_type: "mcp_server", resource_id: ctx.server(side), state: "off", reason: "parity" }), expect: [200, 201, 204] })
    await command(s, "agenthub sync", "sync after deny", side => ["sync", ...at(side), "--once"], { expect: 0 })
    await files(s, "files after sync with the server denied")
    await command(s, "agenthub why", "why denied tool", side => ["why", `mcp__hub__${names[side].echo}`, ...at(side)])
    const denied = await s.both(async (hub, side) => {
      const snapshot = join(hub.root, "home/cli-state/parity-snapshot.json")
      const current = await hub.request("GET", `/api/sync/snapshot/${agent(side)}`, { auth: "daemon" })
      await writeFile(snapshot, JSON.stringify(current.body))
      return hub.stdio("gateway", ["--agent", agent(side)], session(side).slice(0, 4), { env: { AGENTHUB_GATEWAY_SNAPSHOT: snapshot } })
    })
    if (denied.left[2].result?.isError !== true) throw new Error("commands / gateway: the reference served a tool that policy denies")
    s.same("gateway session with the server denied", denied)
    await command(s, "agenthub-gateway", "gateway without agent", [], { kind: "gateway", expect: 1 })
  },
  async reads() {},
}
