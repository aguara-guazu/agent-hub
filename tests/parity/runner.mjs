/* global fetch, setTimeout */
import { spawn } from "node:child_process"
import { randomBytes } from "node:crypto"
import { cp, mkdir, mkdtemp, rm, writeFile } from "node:fs/promises"
import { createServer } from "node:net"
import { tmpdir } from "node:os"
import { dirname, join, resolve } from "node:path"
import { fileURLToPath } from "node:url"
import { compareResponses, startMutationProxy } from "./lib.mjs"
import { liveMcpInventory, sourceInventory } from "./inventory.mjs"

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "../..")
const MODULES = ["connections", "assistants", "agents", "memory", "mcp", "skills", "transcriptions", "schedules", "sharing"]
const WAIT_LIMIT = 120
const VOLATILE_RULES = [
  "UUID or opaque identifiers in id, *_id, id_*, token, session_key, secret, nonce, and state fields become <identifier>.",
  "ISO-8601 values in timestamp-like fields become <timestamp>.",
  "Port values become <port>.",
  "Connection, Date, Keep-Alive, and Transfer-Encoding headers are ignored; all other headers and array order are compared.",
]

export function moduleTransitions(id) {
  return [{ id, enabled: true }, { id, enabled: false }, { id, enabled: true }]
}

export function allModulesOff(ids = MODULES) {
  return ids.map(id => ({ id, enabled: false }))
}

export function parseArguments(argv) {
  const values = new Map()
  for (let index = 0; index < argv.length; index += 2) {
    if (!argv[index]?.startsWith("--")) throw new Error(`expected an option, received ${argv[index] ?? "nothing"}`)
    values.set(argv[index].slice(2), argv[index + 1])
  }
  const required = name => {
    const value = values.get(name)
    if (!value) throw new Error(`--${name} is required`)
    return value
  }
  return {
    left: { command: required("left-command") },
    right: { command: required("right-command") },
    dataDirectory: resolve(required("data-dir")),
    outputDirectory: resolve(values.get("output-dir") ?? join(ROOT, ".parity-results")),
  }
}

async function freePort() {
  const server = createServer()
  await new Promise(resolveDone => server.listen(0, "127.0.0.1", resolveDone))
  const address = server.address()
  const port = typeof address === "object" && address ? address.port : 0
  await new Promise(resolveDone => server.close(resolveDone))
  return port
}

async function copySyntheticData(source, destination) {
  await mkdir(destination, { recursive: true })
  try { await cp(source, destination, { recursive: true, errorOnExist: false }) } catch (error) {
    if (error?.code !== "ENOENT") throw error
  }
}

async function makeSecurityStub(directory) {
  await mkdir(directory, { recursive: true })
  const path = join(directory, "security")
  await writeFile(path, "#!/bin/sh\necho 'security is unavailable in parity isolation' >&2\nexit 1\n", { mode: 0o755 })
}

function spawnHub(label, command, directory, port) {
  const home = join(directory, "home")
  const state = join(directory, "state")
  const bin = join(directory, "bin")
  const bootstrap = `parity-${label}-${randomBytes(24).toString("hex")}`
  const executablePath = dirname(process.execPath)
  const environment = {
    HOME: home,
    PATH: `${bin}:${executablePath}:/usr/bin:/bin`,
    AGENTHUB_HUB_HOST: "127.0.0.1",
    AGENTHUB_HUB_PORT: String(port),
    AGENTHUB_LOCAL_MODE: "1",
    AGENTHUB_STARTER_CATALOG: "0",
    AGENTHUB_DATABASE_PATH: join(state, "hub.db"),
    AGENTHUB_MEMORY_DIR: join(state, "memory"),
    AGENTHUB_JWT_SECRET: `parity-jwt-${randomBytes(24).toString("hex")}`,
    AGENTHUB_DESKTOP_BOOTSTRAP_TOKEN: bootstrap,
    AGENTHUB_NETWORK: "loopback",
    AGENTHUB_DHT_BOOTSTRAP: "127.0.0.1:1",
  }
  const child = spawn(command.replaceAll("{port}", String(port)), { cwd: ROOT, shell: true, env: environment, stdio: ["ignore", "pipe", "pipe"] })
  let output = ""
  child.stdout.on("data", chunk => { output += String(chunk) })
  child.stderr.on("data", chunk => { output += String(chunk) })
  return { base: `http://127.0.0.1:${port}`, bootstrap, child, directory, output: () => output }
}

async function waitForHub(hub) {
  for (let attempt = 0; attempt < WAIT_LIMIT; attempt += 1) {
    try { if ((await fetch(`${hub.base}/health`)).ok) return } catch { /* process is still starting */ }
    await new Promise(resolveDone => setTimeout(resolveDone, 100))
  }
  throw new Error(`hub did not start at ${hub.base}: ${hub.output().slice(-1200)}`)
}

async function stopHub(hub) {
  if (hub.child.exitCode !== null || hub.child.signalCode !== null) return
  hub.child.kill("SIGTERM")
  await Promise.race([
    new Promise(resolveDone => hub.child.once("exit", resolveDone)),
    new Promise(resolveDone => setTimeout(resolveDone, 5_000)),
  ])
  if (hub.child.exitCode === null && hub.child.signalCode === null) hub.child.kill("SIGKILL")
}

async function authorization(hub) {
  const response = await fetch(`${hub.base}/api/auth/desktop-session`, { method: "POST", headers: { Authorization: `Bearer ${hub.bootstrap}` } })
  if (!response.ok) throw new Error(`desktop session failed for ${hub.base}: HTTP ${response.status}`)
  return (await response.json()).access_token
}

async function request(hub, token, path, method = "GET", body) {
  const response = await fetch(`${hub.base}${path}`, {
    method,
    headers: { Authorization: `Bearer ${token}`, ...(body === undefined ? {} : { "content-type": "application/json" }) },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  })
  const contentType = response.headers.get("content-type") ?? ""
  const text = await response.text()
  let parsed = text
  if (contentType.includes("application/json") && text) {
    try { parsed = JSON.parse(text) } catch { /* comparison retains the text */ }
  }
  return { status: response.status, headers: Object.fromEntries(response.headers), body: parsed }
}

async function paired(label, left, right, path, method, body) {
  const [leftResponse, rightResponse] = await Promise.all([request(left.hub, left.token, path, method, body), request(right.hub, right.token, path, method, body)])
  try { compareResponses(leftResponse, rightResponse) } catch (error) { throw new Error(`${label}: ${error.message}`) }
  return leftResponse
}

const DOMAIN_CASES = {
  connections: { read: ["/api/memory/jira-settings"], write: ["/api/memory/jira-settings", "PUT", { default_site_url: "" }], invalid: ["/api/memory/jira-settings", "PUT", { default_site_url: 7 }] },
  assistants: { read: ["/api/assistants/settings"], write: ["/api/assistants/chat", "POST", { text: "parity synthetic assistant request" }], invalid: ["/api/assistants/chat", "POST", {}] },
  agents: { read: ["/api/machines"], write: ["/api/machines/enroll", "POST", { hostname: "parity-agent", os: "test", daemon_version: "1.0.1" }], invalid: ["/api/machines/enroll", "POST", { hostname: 1 }] },
  memory: { read: ["/api/memory/call", "POST", { operation: "list_notes", input: {} }], write: ["/api/memory/call", "POST", { operation: "write_note", input: { text: "parity synthetic note" } }], invalid: ["/api/memory/call", "POST", { operation: "write_note", input: {} }] },
  mcp: { read: ["/api/catalog/servers"], write: ["/api/catalog/servers", "POST", { slug: "parity-server", display_name: "Parity server", transport: "stdio", command: process.execPath }], invalid: ["/api/catalog/servers", "POST", { slug: "bad", transport: "stdio" }] },
  skills: { read: ["/api/catalog/skills"], write: ["/api/catalog/skills", "POST", { slug: "parity-skill", display_name: "Parity skill", description: "Synthetic parity fixture", body: "Read synthetic parity fixture." }], invalid: ["/api/catalog/skills", "POST", { slug: "bad" }] },
  transcriptions: { read: ["/api/memory/media"], write: ["/api/memory/media", "PUT", { enabled: false }], invalid: ["/api/memory/media", "PUT", {}] },
  schedules: { read: ["/api/memory/schedules"], write: ["/api/automations", "PUT", { notify_delivery: false, workday_hours: 6.5 }], invalid: ["/api/automations", "PUT", { workday_hours: 30 }] },
  sharing: { read: ["/api/memory/sharing/call", "POST", { operation: "status" }], write: ["/api/memory/sharing/call", "POST", { operation: "rename", name: "Parity Hub" }], invalid: ["/api/memory/sharing/call", "POST", { operation: "rename", name: "" }] },
}

async function domainCase(id, left, right) {
  const test = DOMAIN_CASES[id]
  const execute = async (label, item) => paired(`${id} ${label}`, left, right, item[0], item[1] ?? "GET", item[2])
  const read = await execute("domain read", test.read)
  const write = await execute("domain write", test.write)
  const after = await execute("domain read after write", test.read)
  const invalid = await execute("domain validation", test.invalid)
  if (invalid.status < 400 || invalid.status >= 500) throw new Error(`${id} invalid fixture expected a client error, received HTTP ${invalid.status}`)
  const denied = await fetch(`${left.hub.base}${test.read[0]}`, { method: test.read[1] ?? "GET" })
  if (denied.status !== 401) throw new Error(`${id} domain permission fixture expected HTTP 401, received ${denied.status}`)
  return { read: read.status, write: write.status, read_after_write: after.status, validation: invalid.status, denied: denied.status, disabled_probe: test.read }
}

async function verifyModule(id, left, right) {
  const summary = { id, read: "not covered", write: "not covered", validation: "not covered", denied: "not covered", transitions: [] }
  const domain = await domainCase(id, left, right)
  summary.read = `domain ${DOMAIN_CASES[id].read[0]}`
  summary.write = `domain ${DOMAIN_CASES[id].write[0]}`
  summary.validation = `domain ${DOMAIN_CASES[id].invalid[0]}`
  summary.denied = `domain ${DOMAIN_CASES[id].read[0]} without bearer -> ${domain.denied}`
  for (const transition of moduleTransitions(id)) {
    const result = await paired(`${id} enabled=${transition.enabled}`, left, right, `/api/modules/${id}`, "PUT", { enabled: transition.enabled })
    if (result.status !== 200) throw new Error(`${id} toggle returned HTTP ${result.status}`)
    if (!transition.enabled) {
      const disabled = await paired(`${id} domain disabled`, left, right, domain.disabled_probe[0], domain.disabled_probe[1] ?? "GET", domain.disabled_probe[2])
      if (disabled.status !== 409) throw new Error(`${id} disabled domain operation expected HTTP 409, received ${disabled.status}`)
      const otherId = MODULES.find(candidate => candidate !== id) ?? id
      await paired(`${id} cross-module domain availability`, left, right, DOMAIN_CASES[otherId].read[0], DOMAIN_CASES[otherId].read[1] ?? "GET", DOMAIN_CASES[otherId].read[2])
    }
    await paired(`${id} cross-module availability`, left, right, "/api/modules")
    summary.transitions.push(transition.enabled ? "on" : "off")
  }
  return summary
}

async function verifyAllDisabled(left, right) {
  for (const transition of allModulesOff()) {
    const response = await paired(`all-disabled ${transition.id}`, left, right, `/api/modules/${transition.id}`, "PUT", { enabled: false })
    if (response.status !== 200 || response.body?.[transition.id] !== false) throw new Error(`all-disabled state was not recorded for ${transition.id}`)
  }
  const state = await paired("all-disabled module settings remain available", left, right, "/api/modules")
  for (const id of MODULES) if (state.body?.[id] !== false) throw new Error(`all-disabled state did not retain ${id}=false`)
}

async function writeInventory(outputDirectory, left, right) {
  const source = await sourceInventory(ROOT)
  const tools = await liveMcpInventory(path => request(left.hub, left.token, path), source)
  const rightTools = await liveMcpInventory(path => request(right.hub, right.token, path), source)
  compareResponses({ status: 200, headers: {}, body: tools }, { status: 200, headers: {}, body: rightTools })
  const inventory = {
    generated_from: "packages/shared/src/modules, packages/**/routes.ts, package.json, and the public /api/catalog/servers endpoint",
    normalization_rules: VOLATILE_RULES,
    modules: source.modules,
    routes: source.routes,
    commands: source.commands,
    mcp_tools: tools,
    uncovered: [
      { interface: "SSE/WebSocket", reason: "No public SSE or WebSocket route was discovered in the generated route inventory." },
      { interface: "MCP tools absent from an empty synthetic catalog", reason: "The command records their schema when the supplied synthetic data declares MCP servers; an empty catalog has no tools to invoke." },
    ],
  }
  await mkdir(outputDirectory, { recursive: true })
  await writeFile(join(outputDirectory, "inventory.json"), `${JSON.stringify(inventory, null, 2)}\n`)
  return inventory
}

async function mutationCheck(left) {
  const probe = await startMutationProxy({ upstream: left.hub.base, mutation: "status" })
  try {
    const baseline = await request(left.hub, left.token, "/api/modules")
    const mutated = await fetch(`${probe.url}/api/modules`, { headers: { Authorization: `Bearer ${left.token}` } })
    const response = { status: mutated.status, headers: Object.fromEntries(mutated.headers), body: await mutated.text() }
    let detected = false
    try { compareResponses(baseline, response) } catch { detected = true }
    if (!detected) throw new Error("mutation proxy status change was not detected")
  } finally { probe.close() }
}

async function run(options) {
  const root = await mkdtemp(join(tmpdir(), "agenthub-parity-"))
  const leftDirectory = join(root, "left")
  const rightDirectory = join(root, "right")
  try {
    await Promise.all([copySyntheticData(options.dataDirectory, leftDirectory), copySyntheticData(options.dataDirectory, rightDirectory)])
    await Promise.all([makeSecurityStub(join(leftDirectory, "bin")), makeSecurityStub(join(rightDirectory, "bin"))])
    const [leftPort, rightPort] = await Promise.all([freePort(), freePort()])
    const leftHub = spawnHub("left", options.left.command, leftDirectory, leftPort)
    const rightHub = spawnHub("right", options.right.command, rightDirectory, rightPort)
    try {
      await Promise.all([waitForHub(leftHub), waitForHub(rightHub)])
      const [leftToken, rightToken] = await Promise.all([authorization(leftHub), authorization(rightHub)])
      const left = { hub: leftHub, token: leftToken }
      const right = { hub: rightHub, token: rightToken }
      const inventory = await writeInventory(options.outputDirectory, left, right)
      const rounds = []
      for (let round = 1; round <= 3; round += 1) {
        const modules = []
        for (const id of MODULES) modules.push(await verifyModule(id, left, right))
        rounds.push({ round, modules })
      }
      await verifyAllDisabled(left, right)
      await mutationCheck(left)
      const summary = { status: "pass", rounds, all_modules_disabled: true, totals: { routes: inventory.routes.length, commands: inventory.commands.length, mcp_tools: inventory.mcp_tools.length }, output: options.outputDirectory }
      await writeFile(join(options.outputDirectory, "summary.json"), `${JSON.stringify(summary, null, 2)}\n`)
      console.log(JSON.stringify(summary))
    } finally {
      await Promise.all([stopHub(leftHub), stopHub(rightHub)])
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  run(parseArguments(process.argv.slice(2))).catch(error => { console.error(error.stack ?? error); process.exitCode = 1 })
}
