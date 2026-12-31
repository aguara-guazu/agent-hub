// Runs the start and the close of desktop/dist/main.js over the one scenario read from stdin. The
// declarations and the block of the single instance are cut out of the compiled file and evaluated
// with the modules of desktop/dist and its supervisors, over the programs of the scenario. Electron,
// the updater and the modules of the desktop are replaced.
import { execFile } from "node:child_process"
import { createHash, randomBytes, randomUUID } from "node:crypto"
import { appendFileSync, existsSync, mkdirSync, readdirSync, readFileSync, realpathSync, writeFileSync, chmodSync } from "node:fs"
import { readFile } from "node:fs/promises"
import { createServer } from "node:net"
import { release } from "node:os"
import { basename, dirname, join } from "node:path"
import { pathToFileURL } from "node:url"

const repository = process.env.REPOSITORY
const load = (name) => import(pathToFileURL(join(repository, "desktop/dist", name)).href)
const workspace = (name) => import(pathToFileURL(join(repository, "packages", name)).href)

const input = await new Promise((resolve) => {
  let text = ""
  process.stdin.setEncoding("utf8")
  process.stdin.on("data", (chunk) => { text += chunk })
  process.stdin.on("end", () => resolve(JSON.parse(text)[0]))
})

const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms))
const tracePath = join(input.stateDir, "trace")
const trace = () => (existsSync(tracePath) ? readFileSync(tracePath, "utf8") : "")
const seen = (needle) => trace().split("\n").filter((line) => line.includes(needle)).length
let exited = false
const record = (...entry) => { if (!exited) appendFileSync(tracePath, `${JSON.stringify(["app", ...entry])}\n`) }
let hungSince = null
const exit = (code) => {
  // To the nearest five seconds, which tells one deadline of a close from another.
  if (hungSince !== null) record("took", Math.round((Date.now() - hungSince) / 5_000) * 5)
  record("exit", code)
  exited = true
}
const signals = {}

const DECLARED = [
  "quitting", "windowMayClose", "stopped", "maintenance", "QUIT_DEADLINE_MS",
  "FORCED_QUIT_DEADLINE_MS", "FORCED_STOP_GRACE_MS", "FORCED_RECORDING_STOP_MS",
  "relaunchAfterQuit", "installOnQuit", "sessionToken", "SESSION_TIMEOUT_MS", "persistentSecret",
  "coreFetch", "bundledTrust", "updateReport", "setUpdateReport", "silentUpdates", "lastPostponed",
  "postpone", "drainClient", "acquireDrain", "cancelDrain", "commitCore", "drainHeaders",
  "hubStopClient", "activeStop", "stopAttempt", "startHubStop", "applyUpdate",
  "applyThroughHubStop", "UPDATE_EXIT_DEADLINE_MS", "updateExiting", "exitForUpdate",
  "exitForRollback", "removeTree", "runtimeOldBundle", "sha256OfFile", "runtimeCurrentMatches",
  "transactionInFlight", "recordStagedTransaction", "ensureWatchdogReady",
  "replaceRecoveryWatchdog", "announceVersion", "setAutoUpdate", "cancelUpdateStops",
  "reconcilePending", "reconcileInheritedIntent", "stopIntentRecovered", "stopIntentCorruptShown",
  "recoverStopIntent", "startUpdateBookkeeping", "restartCore", "syncNow", "upgradeFailure",
  "waitForSession", "showStartupFailure", "bindProblem", "answersAsHub", "ensureCorePort",
  "syncDaemonUrl", "migrateWindowsLoginItem", "forceQuit", "quitRun", "quitView", "quitTicker",
  "quitStatusLine", "boundedQuitStep", "stopHubForQuit", "quitDeadline", "forcedDeadline", "quit",
  "gotLock",
]

async function declarations() {
  const ts = (await import(pathToFileURL(join(repository, "node_modules/typescript/lib/typescript.js")).href)).default
  const source = readFileSync(join(repository, "desktop/dist/main.js"), "utf8")
  const file = ts.createSourceFile("main.js", source, ts.ScriptTarget.Latest, true, ts.ScriptKind.JS)
  const wanted = new Set(DECLARED)
  const found = []
  let block = false
  for (const statement of file.statements) {
    if (ts.isIfStatement(statement) && statement.expression.getText(file) === "!gotLock") {
      found.push(statement.getText(file))
      block = true
      continue
    }
    const names = ts.isFunctionDeclaration(statement)
      ? [statement.name.text]
      : ts.isVariableStatement(statement)
        ? statement.declarationList.declarations.map((one) => one.name.getText(file))
        : []
    if (!names.some((name) => wanted.has(name))) continue
    names.forEach((name) => wanted.delete(name))
    found.push(statement.getText(file))
  }
  if (wanted.size || !block) throw new Error(`main.js lacks ${[...wanted, block ? "" : "the lock block"].join(", ")}`)
  return found.join("\n")
}

const { CoreSupervisor } = await load("supervisor.js")
const { waitForDesktopSession } = await load("session.js")
const hubStop = await load("hub-stop.js")
const intents = await load("stop-intent.js")
const { DrainClient, DRAIN_SECRET_HEADER } = await load("update-lease.js")
const updaterModule = await load("updater.js")
const { UpdateStore, UpdateStateCorruptError } = await load("update-state.js")
const transactions = await load("update-transaction.js")
const rollback = await load("update-rollback.js")
const { coreStartTime } = await load("process-identity.js")
// The first answer of PowerShell may take longer than 1.0.3 waits for it.
if (process.platform === "win32") {
  for (let left = 5; left > 0 && typeof await coreStartTime(process.pid) !== "string"; left--);
}
const { recoverTransaction, settled } = await load("update-recovery.js")
const { parseTrustSet } = await load("update-trust.js")
const { postponedLine } = await load("update-report.js")
const { hiddenUpdateLaunch, updateRelaunchArgs } = await load("silent-updates.js")
const { t, setActiveLanguage } = await load("i18n.js")
const { buildReport, LogFile, tailLog } = await workspace("memory/dist/report.js")
const { DaemonApp, loadConfig } = await workspace("daemon/dist/index.js")
setActiveLanguage("es")

const handlers = {}
const app = {
  getVersion: () => input.version,
  getPath: (name) => (name === "home" ? input.home : input.stateDir),
  isPackaged: false,
  requestSingleInstanceLock: () => true,
  releaseSingleInstanceLock: () => record("release_lock"),
  hasSingleInstanceLock: () => true,
  on: (name, handler) => { handlers[name] = handler },
  whenReady: () => Promise.resolve(),
  relaunch: (options) => record("relaunch", options?.args ?? null),
  exit,
  quit: () => {
    let prevented = false
    handlers["before-quit"]?.({ preventDefault: () => { prevented = true } })
    if (!prevented) exit(0)
  },
}

const answers = [...(input.answers ?? [])]
const dialog = {
  showMessageBox: async (options) => {
    record("dialog", options.title, options.message, options.detail, options.buttons, options.defaultId, options.cancelId)
    return { response: answers.shift() ?? options.cancelId }
  },
  showErrorBox: (title, message) => record("error_box", title, message),
}

const bootstrap = randomBytes(32).toString("base64url")
const logs = join(input.stateDir, "logs")
const coreEnv = {
  AGENTHUB_HUB_PORT: String(input.port), AGENTHUB_LOG_DIR: logs,
  AGENTHUB_DESKTOP_BOOTSTRAP_TOKEN: bootstrap,
}
const daemonEnv = { AGENTHUB_LOG_DIR: logs }
const coreSupervisor = new CoreSupervisor({ command: input.fake, args: [], env: coreEnv, stopGraceMs: 18_000 })
const daemonSupervisor = new CoreSupervisor({ command: input.fake, args: ["daemon"], env: daemonEnv })
const store = new UpdateStore(input.stateDir)

const environment = {
  record,
  signals,
  app,
  dialog,
  process: {
    pid: process.pid, execPath: input.executable, platform: process.platform, arch: process.arch,
    env: { AGENTHUB_HUB_PORT: String(input.port) }, argv: [input.executable, ...input.args],
    once: (name, handler) => { signals[name] = handler }, on: () => {},
  },
  BrowserWindow: { getAllWindows: () => [{ destroy: () => record("destroy_windows") }] },
  clipboard: { writeText: (text) => record("copy", text) },
  shell: { openExternal: async (url) => record("open_external", url) },
  powerMonitor: { on: () => {} },
  CORE_HOST: "127.0.0.1", DEFAULT_CORE_PORT: 8765, FALLBACK_CORE_PORTS: [18765, 28765, 38765, 48765],
  CORE_PORT: input.port, CORE_BASE_URL: `http://127.0.0.1:${input.port}`,
  portFile: join(input.stateDir, "hub-port"),
  stateDir: input.stateDir, logsDir: logs, appDir: input.stateDir,
  coreLog: { write: () => {} }, daemonLog: { write: () => {} },
  desktopBootstrap: bootstrap, updateDrainSecret: "drain-secret", inheritedTransaction: undefined,
  coreEnv, coreSupervisor, daemonSupervisor, overrideSafe: true,
  environment: () => ({
    Versión: input.version, Sistema: `${process.platform} ${release()} (${process.arch})`, Empaquetada: "no",
  }),
  SilentUpdates: class { start() {} stop() {} async run() {} },
  updateHints: { start: () => {}, stop: () => {} },
  updater: {
    check: async () => ({ state: "disabled" }), prepare: async () => ({ state: "ready" }),
    cleanup: () => {}, bridgesAtRisk: async () => 0,
  },
  updateStore: store,
  updaterLog: (line) => coreLogWrite(line),
  UpgradeWindow: class {
    constructor() { record("upgrade new") }
    async show(state) { record("upgrade show", state.revision, state.error) }
    close() { record("upgrade close") }
  },
  recordings: {
    active: false,
    start: () => record("modules start"),
    onWake: () => {},
    stopForQuit: () => {
      record("stop_recording")
      if (!input.recordingHangs) return Promise.resolve()
      hungSince = Date.now()
      return new Promise(() => {})
    },
  },
  schedules: { start: () => {}, wake: () => {}, close: () => {} },
  assistants: { start: () => {}, poll: async () => {}, close: () => {} },
  claudeSession: { start: () => {}, close: () => record("modules close") },
  // On Windows it is asked before the start, and an instance with folders of its own has none.
  skipLoginItems: () => true,
  registerIpc: () => {},
  createTray: () => {},
  createWindow: (_token, hidden) => {
    // The daemon writes its start on its own time.
    const until = Date.now() + 10_000
    while (!seen('["daemon","start"]') && Date.now() < until) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10)
    record("ready", hidden)
  },
  registerShowWindowShortcut: () => {},
  showWindow: () => {},
  refreshTray: () => {},
  broadcastCoreState: () => {},
  applyLanguagePreference: () => {},
  onLanguageChange: () => {},
  liveWindow: () => ({
    isVisible: () => true, isMinimized: () => false, loadURL: async () => record("reload"),
  }),
  consoleUrl: (token) => token,
  recordDesktopVisibility: () => {},
  pollPendingRestarts: async () => {},
  PENDING_RESTART_POLL_MS: 60_000,
  loadBundledTrust: () => ({ kind: "absent" }),
  join, basename, dirname, existsSync, mkdirSync, readdirSync, readFileSync, realpathSync, writeFileSync,
  chmodSync, readFile, createHash, randomBytes, randomUUID, execFile, createServer, release,
  t, UpdateStateCorruptError, DaemonApp, loadConfig, buildReport, LogFile, tailLog,
  waitForDesktopSession, hiddenUpdateLaunch, updateRelaunchArgs,
  ...hubStop,
  ...intents,
  DrainClient, DRAIN_SECRET_HEADER,
  realBundlePath: updaterModule.realBundlePath,
  revalidateArtifact: updaterModule.revalidateArtifact,
  newTransactionId: updaterModule.newTransactionId,
  fsyncPath: updaterModule.fsyncPath,
  ...transactions,
  processStartTime: rollback.processStartTime,
  probeProcessStart: rollback.probeProcessStart,
  coreStartTime,
  whenStablyHealthy: rollback.whenStablyHealthy,
  confirmWhenHealthy: rollback.confirmWhenHealthy,
  HEALTH_DEADLINE_MS: rollback.HEALTH_DEADLINE_MS,
  HEALTH_PROBE_TIMEOUT_MS: rollback.HEALTH_PROBE_TIMEOUT_MS,
  recoverTransaction, settled, parseTrustSet, postponedLine,
  runtimeBundlePath: () => null, memoryCredentialPath: () => null,
  probeMemoryMcp: async () => true,
  collectRuntimes: async () => {},
  prepareWatchdog: async () => { throw new Error("sin watchdog") },
  prepareGatewayRuntime: async () => {},
}
function coreLogWrite(line) { api?.log(line) }

let api = null
const code = await declarations()
// Names declared by the cut statements cannot also be parameters.
for (const name of DECLARED) delete environment[name]

const build = new Function(...Object.keys(environment), `
return (register) => {
register({
  log: (line) => coreLog.write(line),
  quit: () => { void quit() },
  force: () => { forceQuit = true; void quit() },
  cancel: () => { quitRun?.cancel() },
  restart: () => restartCore(),
  sync: () => syncNow(),
  signal: () => { signals.SIGTERM() },
  switch: (enabled) => record("switch", setAutoUpdate(enabled), updateReport.phase),
})
${code}
}`)
build(...Object.values(environment))((found) => { api = found })

const until = async (holds, what) => {
  const limit = Date.now() + 90_000
  while (!holds()) {
    if (Date.now() > limit) throw new Error(`nothing after ${what}: ${trace()}`)
    await delay(10)
  }
}

for (const [step, value, count] of input.steps) {
  if (step === "wait") await until(() => seen(value) >= (count ?? 1), value)
  else if (step === "sleep") await delay(value)
  else if (step === "quit" || step === "force" || step === "cancel" || step === "signal") api[step]()
  else if (step === "switch") api.switch(value)
  else {
    let failed = null
    try { await api[step]() } catch (error) { failed = error.message }
    record(step, failed)
  }
}
await until(() => exited, "the steps")
process.stdout.write("[{}]")
process.exit(0)
