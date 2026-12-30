// What the daemon of 1.0.2 writes, computes and asks of the hub. With `serve` it is only the
// synthetic hub, so that the Rust daemon meets the same answers; otherwise it prints its own
// observations as one JSON line.
import { mkdtempSync, readFileSync, rmSync } from "node:fs"
import { createServer } from "node:http"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const dist = (file) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/daemon/dist/${file}`).href)

const snapshot = { agent_instance_id: "agent/1", snapshot_hash: "h1", servers: [], skills: [], denied: [], n: 1.5, text: "á\u2028\"" }
const ok = (body) => ({ status: 200, body: JSON.stringify(body) })
const scripts = {
  client: [
    ok({ machine: { id: "m" }, agents: [{ id: "a" }] }),
    { status: 401, body: JSON.stringify({ detail: "no ".repeat(100) }) },
    { status: 404, body: JSON.stringify({ other: [1] }) },
    { status: 409, body: JSON.stringify({ detail: { a: 1 } }) },
    { status: 400, body: "<html>" },
    { status: 500, body: "" }, { status: 503, body: "" }, ok({ after: "retries" }),
    { status: 500, body: "" }, { status: 502, body: "" }, { status: 500, body: "" },
    ok([1]),
    { status: 200, body: "nope" },
    ok([{ id: "registered" }]),
    ok({ not: "a list" }),
    ok({}),
    ok({ created: ["a"], updated: [2], skipped: [{ slug: "s", reason: "r" }, {}] }),
    { status: 500, body: "" },
    ok({ why: "denied" }),
  ],
  snapshots: [ok(snapshot), { status: 304, body: "" }, { status: 500, body: "" }, { status: 500, body: "" }, { status: 403, body: "{}" }, ok({ no: "agent" })],
  enroll: [
    ok({ access_token: "session" }), ok({ machine: { id: "m1" }, token: "machine-token" }),
    { status: 401, body: "{}" },
    ok({}),
    ok({ access_token: "local", user: { email: "synthetic@example.invalid" } }),
    ok({ access_token: "local" }),
    { status: 500, body: "" },
    ok({ token: "t" }),
  ],
}

let queue = []
let log = []
const server = createServer(async (request, response) => {
  let body = ""
  for await (const chunk of request) body += chunk
  if (request.url.startsWith("/__script/")) {
    queue = [...scripts[request.url.slice(10)]]
    log = []
    return response.end()
  }
  if (request.url === "/__log") return response.end(JSON.stringify(log))
  log.push({ method: request.method, url: request.url, authorization: request.headers.authorization ?? null, type: request.headers["content-type"] ?? null, body })
  const next = queue.shift() ?? { status: 599, body: "" }
  response.writeHead(next.status, { "content-type": "application/json" }).end(next.body)
})
await new Promise((done) => server.listen(0, "127.0.0.1", done))
const origin = `http://127.0.0.1:${server.address().port}`

if (process.argv[2] === "serve") {
  process.stdout.write(`${origin}\n`)
  process.stdin.resume()
  process.stdin.on("end", () => process.exit(0))
} else {
  const { DaemonState } = await dist("state.js")
  const config = await dist("config.js")
  const sync = await dist("sync.js")
  const attempt = async (work) => {
    try {
      return { value: (await work()) ?? null }
    } catch (error) {
      return { error: error.message, status: error.status ?? 0 }
    }
  }
  const script = async (name) => fetch(`${origin}/__script/${name}`)
  const observed = async () => (await fetch(`${origin}/__log`)).json()
  const seen = {}
  const root = mkdtempSync(join(tmpdir(), "hub-daemon-"))

  // State files.
  const state = new DaemonState(join(root, "state"))
  state.saveCredentials({ controlPlaneUrl: "http://h", machineId: "m", userEmail: "synthetic@example.invalid", token: "secret" })
  state.saveSnapshot(snapshot)
  state.saveSnapshot({ agent_instance_id: "2", snapshot_hash: "h2" })
  state.saveAgents([{ id: "a", cli_kind: "kiro", "10": true, "2": [] }, {}])
  state.recordManaged({ agentId: "b", cliKind: "kiro", home: "/h", written: ["x"], removed: [], drift: [] })
  state.recordManaged({ agentId: "B", cliKind: "codex_cli", home: "/h", written: [], removed: ["y"], drift: ["z"] })
  state.recordManaged({ agentId: "b", cliKind: "kiro", home: "/h2", written: [], removed: [], drift: [] })
  const ports = [state.portFor("z", 100), state.portFor("a", 100, (port) => port !== 101), state.portFor("z", 500), state.portFor("10", 100)]
  const full = await attempt(async () => state.portFor("none", 1, () => false))
  const files = {}
  for (const name of ["credentials.json", "snapshots/agent_1.json", "snapshots/2.json", "agents.json", "managed.json", "ports.json"]) files[name] = readFileSync(join(state.root, name), "utf8")
  seen.state = { files, ports, full, hashes: [state.knownHash("agent/1"), state.knownHash("absent")], ids: state.snapshotAgentIds(), prepared: state.hubPrepared(), described: { ...state.describe(), state_dir: "<root>" } }

  // Configuration.
  const environments = [
    {}, { AGENTHUBD_LOCAL: "1", AGENTHUBD_HUB_PORT: " 9001x" }, { AGENTHUBD_LOCAL: "No", AGENTHUBD_URL: " http://x/api/ " },
    { AGENTHUBD_GATEWAY_TRANSPORT: "HTTP", AGENTHUBD_REQUEST_TIMEOUT: "2.5s", AGENTHUBD_POLL_SECONDS: "-3", AGENTHUBD_GATEWAY_PATH: "" },
    { AGENTHUBD_HUB_PORT: "port" }, { AGENTHUBD_GATEWAY_TRANSPORT: "tcp" }, { AGENTHUBD_REQUEST_TIMEOUT: "x" },
    { AGENTHUBD_STATE_DIR: "/s", AGENTHUBD_HOME_DIR: "/h", AGENTHUBD_TOKEN: " t " },
  ]
  const saved = { ...process.env }
  const home = join(root, "home")
  seen.config = []
  for (const env of environments) {
    for (const key of Object.keys(process.env)) if (key.startsWith("AGENTHUBD_")) delete process.env[key]
    // Windows takes the home from USERPROFILE and the state from the folder of the account.
    for (const name of ["APPDATA", "LOCALAPPDATA"]) delete process.env[name]
    Object.assign(process.env, { HOME: home, USERPROFILE: home }, env)
    seen.config.push({ env, result: await attempt(async () => config.loadConfig({ home: undefined })) })
  }
  Object.assign(process.env, saved)
  seen.home = home
  seen.bases = ["http://a/", "http://a/api", "http://a/api//", "  "].map((url) => { try { return config.apiBase(url) } catch (error) { return error.message } })

  // The client.
  const options = { sleep: async () => {}, maxAttempts: 3 }
  const client = new sync.SyncClient(`${origin}/api/`, "token", options)
  await script("client")
  const record = { agent_id: "a", server_slug: "s", tool_name: "t", exposed_name: "s_t", decision: "allow", denial_reason: "", args_digest: "d", duration_ms: 3, error: "" }
  const calls = [
    () => client.bootstrap(), () => client.bootstrap(), () => client.bootstrap(), () => client.bootstrap(), () => client.bootstrap(),
    () => client.bootstrap(), () => client.bootstrap(), () => client.bootstrap(), () => client.bootstrap(),
    () => client.registerAgents("m", [{ cli_kind: "kiro" }]), () => client.registerAgents("m", []),
    () => client.report("a", { connected: false, listedHash: "", unmanaged: { b: 1 }, driftDetail: "d" }),
    () => client.putExternalSkills([{ slug: "s" }]), () => client.reportToolCall(record), () => client.explain("a b", "mcp_tool", "x&y=z"),
  ]
  seen.client = []
  for (const call of calls) seen.client.push(await attempt(call))
  seen.clientLog = await observed()

  await script("snapshots")
  const other = new DaemonState(join(root, "other"))
  const rounds = new sync.SnapshotSync(new sync.SyncClient(`${origin}/api`, "token", { ...options, maxAttempts: 2 }), other, { pollSeconds: 7 })
  seen.rounds = []
  for (let round = 0; round < 4; round++) {
    const outcome = await rounds.refresh("agent/1", round === 3 ? { wait: 0 } : {})
    seen.rounds.push({ ...outcome, described: sync.describeOutcome(outcome), degraded: Object.keys(rounds.degradedAgents) })
  }
  seen.unnamed = await attempt(() => rounds.refresh("x"))
  seen.roundsLog = await observed()

  await script("enroll")
  seen.enroll = []
  for (const call of [
    () => sync.enrollMachine(`${origin}/api`, { email: "synthetic@example.invalid", password: "p", hostname: "host" }),
    () => sync.enrollMachine(`${origin}/api`, { email: "e", password: "p", hostname: "host" }),
    () => sync.enrollMachine(`${origin}/api`, { email: "e", password: "p", hostname: "host" }),
    () => sync.desktopSession(`${origin}/api`, "boot"), () => sync.desktopSession(`${origin}/api`, "boot"), () => sync.desktopSession(`${origin}/api`, "boot"),
    () => sync.enrollWithSession(`${origin}/api/`, { accessToken: "s", hostname: "h", osName: "o", daemonVersion: "1" }),
  ]) seen.enroll.push(await attempt(call))
  seen.enrollLog = await observed()

  rmSync(root, { recursive: true, force: true })
  process.stdout.write(`${JSON.stringify(seen)}\n`, () => process.exit(0))
}
