// Runs the update orchestration of desktop/dist/main.js over one scenario read from stdin. The
// declarations are cut out of the compiled file and evaluated with the modules of desktop/dist,
// with the core, the app and its supervisors replaced by the scenario.
import { execFile } from "node:child_process"
import { createHash, randomBytes, randomUUID } from "node:crypto"
import { existsSync, readdirSync, readFileSync, realpathSync } from "node:fs"
import { readFile } from "node:fs/promises"
import { basename, dirname, join } from "node:path"
import { pathToFileURL } from "node:url"

const repository = process.env.REPOSITORY
const load = (name) => import(pathToFileURL(join(repository, "desktop/dist", name)).href)

const input = await new Promise((resolve) => {
  let text = ""
  process.stdin.setEncoding("utf8")
  process.stdin.on("data", (chunk) => { text += chunk })
  process.stdin.on("end", () => resolve(JSON.parse(text)))
})

const message = (error) => (error instanceof Error ? error.message : String(error))
const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

const DECLARED = [
  "quitting", "installOnQuit", "bundledTrust", "updateReport", "setUpdateReport", "silentUpdates",
  "lastPostponed", "postpone", "drainClient", "acquireDrain", "cancelDrain", "commitCore",
  "drainHeaders", "hubStopClient", "activeStop", "stopAttempt", "startHubStop", "applyUpdate",
  "applyThroughHubStop", "UPDATE_EXIT_DEADLINE_MS", "updateExiting", "exitForUpdate",
  "exitForRollback", "removeTree", "runtimeOldBundle", "sha256OfFile", "runtimeCurrentMatches",
  "transactionInFlight", "recordStagedTransaction", "ensureWatchdogReady",
  "replaceRecoveryWatchdog", "announceVersion", "cancelUpdateStops", "reconcilePending",
  "reconcileInheritedIntent", "stopIntentRecovered", "stopIntentCorruptShown", "recoverStopIntent",
  "startUpdateBookkeeping",
]

async function declarations() {
  const ts = (await import(pathToFileURL(join(repository, "node_modules/typescript/lib/typescript.js")).href)).default
  const source = readFileSync(join(repository, "desktop/dist/main.js"), "utf8")
  const file = ts.createSourceFile("main.js", source, ts.ScriptTarget.Latest, true, ts.ScriptKind.JS)
  const wanted = new Set(DECLARED)
  const found = []
  for (const statement of file.statements) {
    const names = ts.isFunctionDeclaration(statement)
      ? [statement.name.text]
      : ts.isVariableStatement(statement)
        ? statement.declarationList.declarations.map((one) => one.name.getText(file))
        : []
    if (!names.some((name) => wanted.has(name))) continue
    names.forEach((name) => wanted.delete(name))
    found.push(statement.getText(file))
  }
  if (wanted.size) throw new Error(`main.js lacks ${[...wanted].join(", ")}`)
  return found.join("\n")
}

const trace = { calls: [], effects: [], logs: [], reports: [] }
const queues = structuredClone(input.routes ?? {})
const core = { pid: 42, state: input.coreStopped ? "stopped" : "running" }
let gone = false
let api = null

// The app ended: the process would be gone, so nothing that follows is recorded.
let exited = false
const record = (list, entry) => { if (!exited) list.push(entry) }

const snapshot = () => {
  if (exited) return
  const found = JSON.stringify(api?.report() ?? null)
  if (trace.reports.at(-1) !== found) trace.reports.push(found)
}

const call = async (path, init = {}) => {
  await null
  const method = init.method ?? "GET"
  record(trace.calls, [method, path, init.body ?? null])
  snapshot()
  const queue = queues[path.split("?")[0]] ?? [{ error: "sin guion" }]
  const step = queue.length > 1 ? queue.shift() : queue[0]
  if (step.stops) core.state = "stopped"
  if (step.gone) gone = true
  if (step.wait) await delay(step.wait)
  if (step.error) throw new Error(step.error)
  return new Response(step.raw ?? JSON.stringify(step.body ?? null), { status: step.status ?? 200 })
}

const { HubStopClient, HubStopRun, guardedQuitStop, reconcileQuitStop, stopReasons, stopReportOf } = await load("hub-stop.js")
const intents = await load("stop-intent.js")
const { DrainClient, DRAIN_SECRET_HEADER } = await load("update-lease.js")
const updaterModule = await load("updater.js")
const { UpdateStore, UpdateStateCorruptError } = await load("update-state.js")
const transactions = await load("update-transaction.js")
const rollback = await load("update-rollback.js")
const { recoverTransaction, settled } = await load("update-recovery.js")
const { parseTrustSet } = await load("update-trust.js")
const { postponedLine } = await load("update-report.js")
const { runtimeBundlePath } = await load("gateway-runtime.js")
const { memoryCredentialPath } = await load("update-probe.js")
const { t, setActiveLanguage } = await load("i18n.js")
setActiveLanguage("es")

const store = new UpdateStore(input.stateDir)
const fakeUpdater = {
  // As a disabled updater, which reads its state before answering.
  check: async () => {
    store.read()
    return { state: "disabled" }
  },
  prepare: async () => ({ state: "ready" }),
  bridgesAtRisk: async () => (input.bridges === "unknown" ? Number.POSITIVE_INFINITY : input.bridges ?? 0),
}

const environment = {
  app: {
    getVersion: () => input.version,
    exit: () => {
      record(trace.effects, "exit")
      snapshot()
      exited = true
    },
    isPackaged: true,
  },
  process: { pid: input.pid, execPath: input.executable, platform: process.platform },
  fetch: (url, init) => call(url.slice(input.baseUrl.length), init),
  CORE_BASE_URL: input.baseUrl,
  sessionToken: "token",
  coreSupervisor: {
    get pid() { return core.pid },
    get state() { return core.state },
    hold: () => {
      record(trace.effects, "hold")
      return () => record(trace.effects, "release")
    },
  },
  daemonSupervisor: { state: "running", stop: async () => { record(trace.effects, "stop_daemon") } },
  SilentUpdates: class {
    constructor(deps) { this.deps = deps }
    stop() { record(trace.effects, "stop_checks") }
  },
  updateHints: { stop: () => {} },
  updater: fakeUpdater,
  updateStore: store,
  updaterLog: (line) => record(trace.logs, line),
  recordings: { active: input.recording === true },
  quit: async () => { record(trace.effects, "quit_to_install") },
  coreFetch: call,
  updateDrainSecret: "drain-secret",
  stateDir: input.stateDir,
  logsDir: join(input.stateDir, "logs"),
  appDir: input.stateDir,
  loadBundledTrust: () => ({ kind: "ok", trust: { keys: input.publisherKeys ? [{}] : [] } }),
  join, basename, dirname, existsSync, readdirSync, realpathSync, readFile, createHash, randomBytes, randomUUID, execFile,
  t, UpdateStateCorruptError,
  HubStopClient, HubStopRun, guardedQuitStop, reconcileQuitStop, stopReasons, stopReportOf,
  ...intents,
  DrainClient, DRAIN_SECRET_HEADER,
  realBundlePath: updaterModule.realBundlePath,
  revalidateArtifact: updaterModule.revalidateArtifact,
  newTransactionId: () => "new00-00000000",
  fsyncPath: updaterModule.fsyncPath,
  ...transactions,
  processStartTime: rollback.processStartTime,
  probeProcessStart: rollback.probeProcessStart,
  coreStartTime: async () => (gone ? null : "start-1"),
  whenStablyHealthy: (deps, onHealthy) => rollback.whenStablyHealthy({
    ...deps, stableMs: deps.stableMs === rollback.HEALTH_DEADLINE_MS ? 60 : 30, pollMs: 10, giveUpMs: 1500,
  }, onHealthy),
  confirmWhenHealthy: (deps) => rollback.confirmWhenHealthy({ ...deps, stableMs: 30, pollMs: 10, giveUpMs: 1500 }),
  HEALTH_DEADLINE_MS: rollback.HEALTH_DEADLINE_MS,
  HEALTH_PROBE_TIMEOUT_MS: rollback.HEALTH_PROBE_TIMEOUT_MS,
  setInterval: (tick) => {
    const timer = setInterval(tick, input.observe)
    timer.unref()
    return timer
  },
  recoverTransaction, settled, parseTrustSet, postponedLine, runtimeBundlePath, memoryCredentialPath,
  probeMemoryMcp: async () => true,
  collectRuntimes: async () => { record(trace.effects, "collect") },
  prepareWatchdog: async () => { throw new Error("el runtime anterior no trae agenthub-watchdog") },
}
// DrainClient takes the start of the core from its own port.
environment.processStartTimeOfCore = async (pid) => (gone ? null : pid === 42 ? "start-1" : rollback.processStartTime(pid))

const code = (await declarations()).replace("startTimeOf: processStartTime,", "startTimeOf: processStartTimeOfCore,")
// Names declared by the cut statements cannot also be parameters.
for (const name of DECLARED) delete environment[name]

const build = new Function(...Object.keys(environment), `${code}
return {
  report: () => updateReport,
  setQuitting: (value) => { quitting = value },
  installOnQuit: () => installOnQuit,
  applyUpdate, cancelUpdateStops, reconcileInheritedIntent, startUpdateBookkeeping,
  check: () => silentUpdates.deps.check(),
}`)
api = build(...Object.values(environment))

let result = null
let error = null
try {
  if (input.flow === "apply") {
    api.setQuitting(input.quitting === true)
    result = await api.applyUpdate(input.update)
  } else if (input.flow === "check") {
    result = (await api.check()).state
  } else if (input.flow === "disable") {
    store.setEnabled(false)
    await api.cancelUpdateStops()
  } else if (input.flow === "reconcile") {
    await api.reconcileInheritedIntent(store.readStopIntent())
  } else if (input.flow === "bookkeeping") {
    await api.startUpdateBookkeeping()
    await delay(input.settle ?? 600)
  }
} catch (failure) {
  error = message(failure)
}
// The other copies of the bundle are removed without being waited for.
await delay(300)
snapshot()
process.stdout.write(JSON.stringify({ ...trace, result, error }))
process.exit(0)
