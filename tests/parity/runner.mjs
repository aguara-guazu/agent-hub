import { cp, mkdir, mkdtemp, rm, writeFile } from "node:fs/promises"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import { parseArgs } from "node:util"
import agents from "./cases/agents.mjs"
import assistants, { background } from "./cases/assistants.mjs"
import commands from "./cases/commands.mjs"
import connections from "./cases/connections.mjs"
import core from "./cases/core.mjs"
import { crossPhase } from "./cases/cross.mjs"
import extras, { snapshot } from "./cases/extras.mjs"
import { restorePhase } from "./cases/restore.mjs"
import mcp from "./cases/mcp.mjs"
import memory from "./cases/memory.mjs"
import schedules from "./cases/schedules.mjs"
import sharing from "./cases/sharing.mjs"
import skills from "./cases/skills.mjs"
import transcriptions from "./cases/transcriptions.mjs"
import { Coverage } from "./coverage.mjs"
import { explain } from "./reasons.mjs"
import { NOT_EXERCISED } from "./accepted.mjs"
import { DEFAULT_COMMANDS, freePort, Hub, prepareSandbox, ROOT } from "./hub.mjs"
import { buildInventory } from "./inventory.mjs"
import { backupMask, difference, RULES, unorderedEvidence } from "./lib.mjs"
import { MUTATIONS, startMutationProxy } from "./proxy.mjs"
import { normalizationFailures } from "./selfcheck.mjs"
import { compareDatabases, compareStateFiles, homeFiles } from "./state.mjs"
import { ANY, NIL, ParityError, Session } from "./session.mjs"

// Order matters: later suites reuse identifiers created by earlier ones.
const SUITES = [memory, mcp, agents, core, skills, connections, schedules, transcriptions, sharing, assistants, extras, commands]
const MODULES = [connections, assistants, agents, memory, mcp, skills, transcriptions, schedules, sharing]

/** Routes that stay reachable with their module off (packages/core/src/modules/routes.ts). */
const STAYS_ON = new Set(["GET /api/memory/recordings/settings", "GET /api/memory/recordings/upcoming", "POST /api/memory/recordings"])
/** Routes the sweep must not call with a valid credential, and why. */
const SWEEP_EXCLUDED = {
  "POST /api/memory/embeddings/native/install": "starts a model download",
  "POST /api/memory/defaults/provider": "runs the first-run setup, which downloads a model and does not answer without network",
  "TRACE /api/memory/mcp": "the fetch API cannot send TRACE",
  "QUERY /api/memory/mcp": "not a method any client of the hub sends",
}
const COMMAND_EXCLUDED = {
  "agenthub run": "endless polling loop; its passes are the ones of `sync --once`",
  "assistants cli": "opens an interactive agent terminal",
}

function exclusion(key) {
  if (key.startsWith("npm run ")) return "development script of the repository, not part of the product interface"
  return SWEEP_EXCLUDED[key] ?? COMMAND_EXCLUDED[key]
}

const { values: options } = parseArgs({ options: {
  "left-command": { type: "string", default: DEFAULT_COMMANDS.hub },
  "right-command": { type: "string", default: DEFAULT_COMMANDS.hub },
  "left-daemon": { type: "string", default: DEFAULT_COMMANDS.daemon },
  "right-daemon": { type: "string", default: DEFAULT_COMMANDS.daemon },
  "left-gateway": { type: "string", default: DEFAULT_COMMANDS.gateway },
  "right-gateway": { type: "string", default: DEFAULT_COMMANDS.gateway },
  "left-port": { type: "string" },
  "right-port": { type: "string" },
  "data-dir": { type: "string" },
  "output-dir": { type: "string", default: join(tmpdir(), "agenthub-parity-results") },
  runs: { type: "string", default: "3" },
  "skip-mutations": { type: "boolean", default: false },
  "skip-right-inventory": { type: "boolean", default: false },
} })

const commandsFor = side => ({ hub: options[`${side}-command`], daemon: options[`${side}-daemon`], gateway: options[`${side}-gateway`] })

async function withPair(workspace, name, seed, action) {
  const hubs = {}
  try {
    for (const side of ["left", "right"]) {
      const root = await prepareSandbox(join(workspace, name, side), seed)
      hubs[side] = new Hub({ label: side, root, port: Number(options[`${side}-port`]) || await freePort(), commands: commandsFor(side) })
    }
    await Promise.all([hubs.left.start(), hubs.right.start()])
    return await action(hubs)
  } finally {
    await Promise.all(Object.values(hubs).map(hub => hub.stop()))
    // A process the hub started may still be closing its files.
    await rm(join(workspace, name), { recursive: true, force: true, maxRetries: 10, retryDelay: 200 })
  }
}

/** One boot of the left hub on an empty directory; both sides then start from identical copies of it. */
async function createSeed(workspace) {
  const seed = join(workspace, "seed")
  if (options["data-dir"]) {
    await cp(resolve(options["data-dir"]), seed, { recursive: true })
    return seed
  }
  const root = await prepareSandbox(join(workspace, "seeding"))
  const hub = new Hub({ label: "seed", root, port: await freePort(), commands: commandsFor("left") })
  try { await hub.start() } finally { await hub.stop() }
  await cp(join(root, "state"), seed, { recursive: true })
  await rm(root, { recursive: true, force: true })
  return seed
}

async function toggle(s, id, enabled) {
  await s.http(`${enabled ? "enable" : "disable"} ${id}`, "PUT", `/api/modules/${id}`, { body: { enabled }, expect: 200 })
}

async function readings(s, suite, ctx) {
  s.captured = []
  try {
    await suite.reads(s, ctx)
    return s.captured
  } finally { s.captured = null }
}

/** Data survives the module being off: each hub must read back what it read before. */
function unchanged(s, label, before, after) {
  before.forEach((step, index) => {
    for (const side of ["left", "right"]) {
      // The JSON-RPC message id advances with every call.
      const content = response => response.body?.jsonrpc ? { ...response.body, id: null } : response.body
      const found = difference(content(step[side]), content(after[index][side]))
      if (found) throw new ParityError(`${s.scope} / ${label}: ${step.label} changed on the ${side} hub: ${found}`)
    }
  })
}

/** Every read of the API that needs no identifier; the assistant timer writes into the assistant ones. */
function crossOptions(inventory) {
  const routes = inventory.routes.filter(route => route.method === "GET" && !route.path.includes(":")).map(route => route.path)
  const assistantReads = routes.filter(path => path.startsWith("/api/assistants")).map(path => {
    const key = `GET ${path}`
    return [key, MASKS[key] ? body => MASKS[key](background(body)) : background]
  })
  return { routes, masks: { ...MASKS, ...Object.fromEntries(assistantReads) } }
}

const concrete = path => path.replace(/:[A-Za-z]+/g, NIL)

async function moduleCycle(s, suite, ctx, inventory) {
  const id = suite.id
  s.scope = `${id} on/off/on`
  const before = await readings(s, suite, ctx)
  await toggle(s, id, false)
  // Routes with their own credential check answer 401 before the module guard runs.
  const owned = inventory.routes.filter(route => route.modules.includes(id) && route.path !== "/api/memory/mcp")
  let rejected = 0
  for (const route of owned) {
    const key = `${route.method} ${route.path}`
    const response = await s.http(`off ${key}`, route.method, concrete(route.path), { body: route.method === "GET" ? undefined : {}, expect: STAYS_ON.has(key) ? ANY : [409, 401] })
    if (response.status === 409) rejected += 1
  }
  if (id === "mcp") await s.rpc("off MCP endpoint", "tools/list", {}, { expect: 409 })
  else await s.rpc("off tool catalog", "tools/list", {}, { expect: 200 })
  if (suite.tool) {
    const [name, args] = suite.tool
    if (id === "mcp") await s.rpc("off tool call", "tools/call", { name, arguments: args }, { expect: 409 })
    else await s.tool(`off tool ${name}`, name, args, { error: true })
  }
  const neighbour = [skills, connections].find(candidate => candidate.id !== id)
  await s.http(`off neighbour ${neighbour.id} still works`, neighbour.probe.method, neighbour.probe.path, { body: neighbour.probe.body, expect: 200 })
  await toggle(s, id, true)
  unchanged(s, "after off/on", before, await readings(s, suite, ctx))
  return { owned_routes: owned.length, rejected_when_off: rejected }
}

async function allDisabled(s, ctx) {
  s.scope = "all modules off"
  const before = []
  for (const suite of MODULES) before.push(await readings(s, suite, ctx))
  for (const suite of MODULES) await toggle(s, suite.id, false)
  await Promise.all(Object.values(s.hubs).map(hub => hub.stop()))
  await Promise.all(Object.values(s.hubs).map(hub => hub.start()))
  const state = await s.http("boot with every module off", "GET", "/api/modules", { expect: 200 })
  for (const suite of MODULES) if (state.left[suite.id] !== false) throw new ParityError(`all modules off: ${suite.id} came back on after the restart`)
  await s.http("health", "GET", "/health", { auth: "none", expect: 200 })
  await s.http("session", "GET", "/api/auth/me", { expect: 200 })
  for (const suite of MODULES) await s.http(`${suite.id} rejected`, suite.probe.method, suite.probe.path, { body: suite.probe.body, expect: 409 })
  await s.rpc("MCP rejected", "tools/list", {}, { expect: 409 })
  // Requirements first: assistants and sharing depend on memory.
  for (const suite of MODULES) await toggle(s, suite.id, true)
  for (const [index, suite] of MODULES.entries()) unchanged(s, `${suite.id} after restart`, before[index], await readings(s, suite, ctx))
}

/**
 * The feed cursor counts scheduler events. Turning memory off logs `decisions.revoked` only if a tick runs
 * before it is back on, so after the module cycles the count depends on timing.
 */
const MASKS = {
  "GET /api/memory/schedules/feed": body => Number.isInteger(body?.cursor) && body.cursor >= 0 ? { ...body, cursor: "<events>" } : body,
  "GET /api/memory/backups": backupMask,
  "GET /api/memory/backups/:id": backupMask,
  "POST /api/memory/backups": backupMask,
  "GET /api/assistants/chat": unorderedEvidence,
}

/** Error contract of everything no flow reached: each route without and with credential, each tool without arguments. */
async function sweep(s, inventory) {
  s.scope = "sweep"
  for (const route of inventory.routes) {
    const key = `${route.method} ${route.path}`
    if (["TRACE", "QUERY"].includes(route.method)) continue
    const body = route.method === "GET" ? undefined : {}
    const mask = MASKS[key]
    await s.http(`anonymous ${key}`, route.method, concrete(route.path), { body, auth: "none", mask, expect: ANY })
    if (SWEEP_EXCLUDED[key]) continue
    await s.http(`empty ${key}`, route.method, concrete(route.path), { body, mask, expect: ANY })
  }
  for (const tool of inventory.tools) if (!s.coverage.tools.has(tool.name)) await s.tool(`empty ${tool.name}`, tool.name, {}, { error: ANY })
}

async function parityRun(workspace, seed, inventory, coverage, run) {
  // Each run has its own record: the sweep must not depend on what earlier runs reached.
  return withPair(workspace, `run-${run}`, seed, async ({ left, right }) => {
    const s = new Session({ left, right, coverage })
    const ctx = {}
    const modules = {}
    const timed = async (name, action) => {
      const start = s.steps
      s.scope = name
      await action()
      modules[name] ??= { steps: 0 }
      modules[name].steps += s.steps - start
    }
    s.scope = "boot"
    coverage.command("core server", true, "boot: every run starts both hubs")
    s.scope = "inventory"
    await s.rpc("tool names and schemas", "tools/list", {})
    for (const suite of SUITES) await timed(suite.id, () => suite.flows(s, ctx))
    for (const suite of MODULES) {
      await timed(suite.id, async () => { Object.assign(modules[suite.id], await moduleCycle(s, suite, ctx, inventory)) })
    }
    await timed("all modules off", () => allDisabled(s, ctx))
    await timed("sweep", () => sweep(s, inventory))
    await timed("state on disk", async () => {
      s.same("files under HOME at the end", await s.both(hub => homeFiles(hub.root)))
      await Promise.all(Object.values(s.hubs).map(hub => hub.stop()))
      await compareStateFiles(s, "files of the memory directory at the end")
      await compareDatabases(s)
    })
    await timed("cross", () => crossPhase(s, crossOptions(inventory)))
    await timed("restore", () => restorePhase(s, ctx, seed))
    if (s.unexpected.length) throw new ParityError(`${s.unexpected.length} steps failed on the reference without declaring it:\n${s.unexpected.join("\n")}`)
    return { run, steps: s.steps, modules }
  })
}

/** Copies the built daemon inside the repository, where it still finds its dependencies, and points `hub` to it. */
async function installElsewhere(hub, index) {
  const directory = join(ROOT, "packages/daemon", `parity-elsewhere-${index}`)
  await cp(join(ROOT, "packages/daemon/dist"), join(directory, "dist"), { recursive: true })
  hub.commands = { ...hub.commands, daemon: `node ${join("packages/daemon", `parity-elsewhere-${index}`, "dist/cli.js")}` }
  return directory
}

async function mutationRun(workspace, seed, inventory, mutation, index) {
  return withPair(workspace, `mutation-${index}`, seed, async ({ left, right }) => {
    // Response alterations go through a proxy; alterations on disk need the commands to reach the hub itself.
    const proxy = mutation.tamper || mutation.database || mutation.state || mutation.cross ? null : await startMutationProxy(right.base, mutation)
    if (proxy) right.base = proxy.url
    const elsewhere = mutation.daemonElsewhere ? await installElsewhere(right, index) : null
    const s = new Session({ left, right, coverage: new Coverage(inventory) })
    let applied = elsewhere ? 1 : 0
    s.tamper = mutation.tamper && (async (root, label) => { if (await mutation.tamper(root, label)) applied += 1 })
    const outcome = failure => {
      const changed = applied + (proxy?.state.applied ?? 0)
      const passed = mutation.control ? failure === null : changed > 0 && failure !== null && mutation.failure.test(failure)
      return { mutation: mutation.name, ok: passed, applied: changed, failure: failure?.slice(0, 220) ?? null }
    }
    try {
      const ctx = {}
      for (const suite of SUITES.filter(candidate => mutation.suites.includes(candidate.id))) {
        s.scope = suite.id
        await suite.flows(s, ctx)
      }
      if (mutation.database || mutation.state) {
        s.scope = "state on disk"
        await Promise.all([left.stop(), right.stop()])
        if (mutation.database) {
          mutation.database(right.root)
          applied += 1
        }
        await compareDatabases(s)
      }
      if (mutation.cross) {
        s.scope = "cross"
        await Promise.all([left.stop(), right.stop()])
        const alter = (root, writer) => {
          if (writer !== left) return
          mutation.cross(root)
          applied += 1
        }
        await crossPhase(s, { ...crossOptions(inventory), alter })
      }
      if (mutation.restore) {
        s.scope = "restore"
        await snapshot(s, ctx)
        await Promise.all([left.stop(), right.stop()])
        await restorePhase(s, ctx, seed)
      }
      return outcome(null)
    } catch (error) {
      if (!(error instanceof ParityError)) throw error
      return outcome(error.message)
    } finally {
      await proxy?.close()
      if (elsewhere) await rm(elsewhere, { recursive: true, force: true })
    }
  })
}

/** Runs `action` over every item, a few at a time. */
async function pooled(items, size, action) {
  const results = []
  let next = 0
  await Promise.all(Array.from({ length: size }, async () => {
    while (next < items.length) {
      const index = next++
      results[index] = await action(items[index], index)
    }
  }))
  return results
}

async function main() {
  const started = Date.now()
  const hidden = normalizationFailures()
  if (hidden.length) throw new ParityError(`normalizations that hide a change: ${hidden.join(", ")}`)
  const workspace = await mkdtemp(join(tmpdir(), "agenthub-parity-"))
  const output = resolve(options["output-dir"])
  await mkdir(output, { recursive: true })
  try {
    const right = options["skip-right-inventory"] ? null : commandsFor("right")
    const inventory = await buildInventory(workspace, { left: commandsFor("left"), right })
    await writeFile(join(output, "inventory.json"), `${JSON.stringify({ ...inventory, normalization_rules: RULES }, null, 2)}\n`)
    const differences = inventory.route_differences
    if (differences && (differences.only_left.length || differences.only_right.length)) {
      throw new ParityError(`routes only on the left hub: [${differences.only_left.join(", ")}]; only on the right hub: [${differences.only_right.join(", ")}]`)
    }
    const seed = await createSeed(workspace)
    let coverage
    const runs = []
    for (let run = 1; run <= Number(options.runs); run += 1) {
      coverage = new Coverage(inventory)
      runs.push(await parityRun(workspace, seed, inventory, coverage, run))
      console.log(`run ${run}: ${runs.at(-1).steps} paired steps, no differences`)
    }
    const mutations = options["skip-mutations"] ? []
      : await pooled(MUTATIONS, 3, (mutation, index) => mutationRun(workspace, seed, inventory, mutation, index))
    const matrix = coverage.matrix(exclusion)
    const unexplained = explain(matrix.rows)
    const without = matrix.rows.filter(row => row.kind !== "command" && row.level !== "success")
      .map(({ kind, key, level, reason, pending, answers }) => ({ kind, key, level, reason, pending, answers }))
    await writeFile(join(output, "coverage.json"), `${JSON.stringify(matrix, null, 2)}\n`)
    const missed = mutations.filter(item => !item.ok)
    const summary = { status: missed.length || unexplained.length ? "fail" : "pass", right_routes_compared: Boolean(differences), seconds: Math.round((Date.now() - started) / 1000), runs, mutations, totals: matrix.totals, modules: matrix.modules, without_success: without, unexplained, not_exercised: NOT_EXERCISED }
    await writeFile(join(output, "summary.json"), `${JSON.stringify(summary, null, 2)}\n`)
    console.table(runs[0].modules)
    console.table(matrix.totals)
    console.table(matrix.modules)
    for (const item of unexplained) console.log(`coverage: ${item}`)
    console.table(mutations.map(({ mutation, ok, applied }) => ({ mutation, ok, applied })))
    for (const item of missed) console.log(`mutation not as expected: ${item.mutation}: ${item.failure}`)
    console.log(`${summary.status} in ${summary.seconds}s, results in ${output}`)
    if (summary.status !== "pass") process.exitCode = 1
  } finally {
    await rm(workspace, { recursive: true, force: true })
  }
}

main().catch(error => {
  console.error(error instanceof ParityError ? `parity failure: ${error.message}` : error.stack)
  process.exitCode = 1
})
