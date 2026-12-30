// The pass of the daemon of 1.0.x. With `serve` it is the synthetic hub both daemons talk to;
// with `run` it drives the 1.0.x daemon through the same steps as the Rust one.
import { mkdirSync } from "node:fs"
import { createServer } from "node:http"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const dist = (file) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/daemon/dist/${file}`).href)

async function serve() {
  let agents, log, down, modules, usage, roster, identified, refusing, long
  const reset = () => { agents = []; log = []; down = false; modules = {}; usage = false; roster = null; identified = false; refusing = false; long = false }
  reset()
  const snapshot = (agent) => ({
    agent_instance_id: agent.id, cli_kind: agent.cli_kind, snapshot_hash: `h-${agent.cli_kind}${long ? "-0123456789abcdef" : ""}`,
    // Only Antigravity gets usage_status: 1.0.x would read the quotas of the others by running
    // their executables.
    servers: [{ slug: "s", tools: ["finish_notes", ...(agent.cli_kind === "antigravity" ? ["chat_join", "usage_status"] : []), ...(usage && agent.cli_kind === "claude_code" ? ["usage_status"] : [])].map((name) => ({ name, exposed_name: `s_${name}` })) }],
    skills: [{ slug: "alpha", display_name: "Alpha", description: "d", body: "b" }],
    denied: [{ resource_type: "mcp_tool", slug: "a/b" }, ...(long ? [{ resource_type: "mcp_tool", slug: "c/d" }] : [])],
  })
  const server = createServer(async (request, response) => {
    let body = ""
    for await (const chunk of request) body += chunk
    const url = new URL(request.url, "http://hub")
    const route = url.pathname.replace(/^\/api/, "")
    const send = (value, status = 200) => response.writeHead(status, { "content-type": "application/json" }).end(JSON.stringify(value))
    if (url.pathname === "/__reset") { reset(); return send({}) }
    if (url.pathname === "/__enable") {
      for (const agent of agents) if (agent.cli_kind === url.searchParams.get("kind")) agent.enabled = url.searchParams.get("on") === "1"
      return send({})
    }
    if (url.pathname === "/__usage") { usage = true; return send({}) }
    // The bootstrap names the user, as an enrollment by token needs.
    if (url.pathname === "/__identify") { identified = true; return send({}) }
    if (url.pathname === "/__agents_off") { modules = { agents: false }; return send({}) }
    // A bootstrap whose `agents` cannot be read: no list, or items without `id` or `cli_kind`.
    if (url.pathname === "/__roster") { roster = url.searchParams.get("as"); return send({}) }
    if (url.pathname === "/__down") { down = true; return send({}) }
    // Registrations fail, and snapshots carry a long hash and a second tool turned off.
    if (url.pathname === "/__refuse") { refusing = true; return send({}) }
    if (url.pathname === "/__long") { long = true; return send({}) }
    if (url.pathname === "/__log") { const taken = log; log = []; return send(taken) }
    log.push({ method: request.method, url: request.url, authorization: request.headers.authorization ?? "", body: body ? JSON.parse(body) : null })
    if (down) return send({ detail: "down" }, 503)
    if (route === "/auth/desktop-session") return send({ access_token: "local", user: { email: "synthetic@example.invalid" } })
    if (route === "/auth/login") return send({ access_token: "local" })
    if (route === "/machines/enroll") return send({ machine: { id: "m" }, token: "machine-token" })
    if (route === "/machines/m/agents") {
      if (refusing) return send({ detail: "refused" }, 500)
      agents.push(...JSON.parse(body).agents.map((item) => ({ ...item, id: `id-${item.cli_kind}`, enabled: true })))
      return send(agents)
    }
    if (route === "/sync/bootstrap") {
      const broken = {
        absent: {},
        null: { agents: null },
        hole: { agents: [null] },
        empty: { agents: [{}] },
        kindless: { agents: agents.map(({ cli_kind, ...rest }) => rest) },
      }
      const listed = broken[roster ?? "list"] ?? { agents }
      return send({ machine_id: "m", ...(identified ? { user_email: "synthetic@example.invalid" } : {}), ...listed, modules })
    }
    if (route === "/sync/external-skills") return send({ created: ["x"], updated: [], removed: [], skipped: [] })
    if (route === "/sync/report") return send({})
    if (route === "/memory/usage/installed") return send({ binding: {} })
    const agent = agents.find((item) => route.endsWith(`/${item.id}`) || url.searchParams.get("agent_id") === item.id)
    if (!agent) return send({ detail: "unknown" }, 404)
    if (request.url.includes(`h-${agent.cli_kind}`)) return response.writeHead(304).end()
    return send(snapshot(agent))
  })
  await new Promise((done) => server.listen(0, "127.0.0.1", done))
  process.stdout.write(`http://127.0.0.1:${server.address().port}\n`)
  process.stdin.resume()
  process.stdin.on("end", () => process.exit(0))
}

async function run([origin, home, stateDir, executable]) {
  // As the packaged desktop app, which is what gives the command with the stable launcher.
  Object.defineProperty(process.versions, "electron", { value: "1" })
  Object.defineProperty(process, "execPath", { value: executable })
  const { DaemonApp } = await dist("app.js")
  const { loadConfig } = await dist("config.js")
  const app = new DaemonApp({ ...loadConfig({ stateDir, home, controlPlaneUrl: origin, local: true }), requestTimeout: 3 }, { maxAttempts: 1 })
  const hub = async (path) => (await fetch(`${origin}${path}`)).json()
  const steps = []
  const enrolled = await app.enrollLocal("bootstrap", "host")
  steps.push({ registered: enrolled.registered.map((a) => a.cliKind), error: enrolled.registerError, log: await hub("/__log") })
  const passes = (report) => ({
    error: report.bootstrapError,
    scanned: Boolean(report.externalScan), sent: Boolean(report.externalSkills),
    agents: report.agents.map((p) => ({
      kind: p.agent.cliKind, source: p.outcome.source, hash: p.snapshotHash, skipped: p.skipped,
      changes: [...new Set(p.changes.map((c) => c.path))].sort(), drift: p.drift.map((d) => d.path),
      written: [...(p.applied?.written ?? [])].sort(),
    })),
  })
  for (const apply of [false, true, true]) {
    steps.push({ ...passes(await app.syncOnce({ apply, wait: 0 })), log: await hub("/__log") })
    // A client that appears after the enrollment.
    mkdirSync(join(home, ".kiro"), { recursive: true })
  }
  await hub("/__down")
  app.externalDirty = true
  steps.push({ ...passes(await app.syncOnce({ apply: true, wait: 0 })), log: await hub("/__log") })
  steps.push({ explain: ["mcp__hub__a_b", "s_finish_notes", "nothing"].map((name) => app.explainToolLocal(name).map(([agent, text]) => [agent.cliKind, text])) })
  process.stdout.write(JSON.stringify(steps), () => process.exit(0))
}

if (process.argv[2] === "serve") await serve()
else await run(process.argv.slice(3))
