// Runs the modules of desktop/dist over one scenario read from stdin and prints what they did.
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const repository = process.env.REPOSITORY
const load = (name) => import(pathToFileURL(join(repository, "desktop/dist", name)).href)

const input = await new Promise((resolve) => {
  let text = ""
  process.stdin.setEncoding("utf8")
  process.stdin.on("data", (chunk) => { text += chunk })
  process.stdin.on("end", () => resolve(JSON.parse(text)))
})

const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms))
const message = (error) => (error instanceof Error ? error.message : String(error))

function fakeCore(scenario, trace, hooks) {
  const queues = structuredClone(scenario.routes ?? {})
  const core = { pid: scenario.core?.pid ?? 42, state: scenario.core?.running === false ? "stopped" : "running" }
  const identities = [...(scenario.core?.identities ?? ["start-1"])]
  let gone = false
  const call = async (path, init) => {
    await null
    trace.calls.push([init.method, path, init.body ?? null, init.headers["Content-Type"] ?? null, init.headers["x-agenthub-update-secret"]])
    const key = path.replace("/api/internal/hub-stop", "").split("?")[0]
    const queue = queues[key] ?? [{ error: "sin guion" }]
    const step = queue.length > 1 ? queue.shift() : queue[0]
    if (step.cancel) hooks.run?.cancel(step.cancel)
    if (step.retry) void hooks.run?.retry()
    if (step.stops) core.state = "stopped"
    if (step.gone) gone = true
    if (step.error) throw new Error(step.error)
    return new Response(step.raw ?? JSON.stringify(step.body ?? null), { status: step.status ?? 200 })
  }
  const startTimeOf = async () => {
    if (gone) return null
    const found = identities.length > 1 ? identities.shift() : identities[0]
    return found === "unknown" ? undefined : found
  }
  return { core, call, startTimeOf }
}

const outcomeOf = (outcome) => ({
  kind: outcome.kind,
  code: outcome.code ?? null,
  uncertain: outcome.uncertain ?? false,
  stopId: outcome.stopId ?? null,
  pid: outcome.pid ?? null,
  start: outcome.start ?? null,
  view: outcome.view?.state ?? null,
})

async function startRun(scenario, trace) {
  const { HubStopClient, HubStopRun } = await load("hub-stop.js")
  const hooks = {}
  const fake = fakeCore(scenario, trace, hooks)
  const client = new HubStopClient({ call: fake.call, secret: "drain-secret", log: (line) => trace.logs.push(line) })
  const create = () => {
    const before = scenario.input.beforeCommit
    const run = new HubStopRun({
      client,
      core: fake.core,
      startTimeOf: fake.startTimeOf,
      log: (line) => trace.logs.push(line),
      pollMs: 1,
      exitWaitMs: 300,
      holdCore: () => { trace.holds++; return () => { trace.releases++ } },
      ...scenario.limits,
    }, {
      sourceId: scenario.input.sourceId,
      reason: scenario.input.reason,
      ...(scenario.input.targetVersion ? { targetVersion: scenario.input.targetVersion } : {}),
      ...(scenario.input.transactionId ? { transactionId: scenario.input.transactionId } : {}),
      ...(before ? { beforeCommit: async () => { trace.beforeCommit++; if (before === "fail") throw new Error("instalador roto") } } : {}),
      onView: (view) => trace.views.push(view.state),
    })
    hooks.run = run
    return run
  }
  return { client, create, fake }
}

const emptyTrace = () => ({ calls: [], logs: [], views: [], holds: 0, releases: 0, beforeCommit: 0 })

const modes = {
  async run({ scenarios }) {
    const results = []
    for (const scenario of scenarios) {
      const trace = emptyTrace()
      const { create } = await startRun(scenario, trace)
      const outcome = await create().done
      await delay(5)
      results.push({ ...trace, outcome: outcomeOf(outcome) })
    }
    return results
  },

  async quit({ scenarios }) {
    const { runQuitFlow, guardedQuitStop } = await load("hub-stop.js")
    const results = []
    for (const scenario of scenarios) {
      const trace = emptyTrace()
      const { client, create, fake } = await startRun(scenario.run, trace)
      let forced = scenario.forced === "already"
      if (scenario.forced === "soon") setTimeout(() => { forced = true }, 100)
      let cleared = 0
      const running = []
      const decision = await guardedQuitStop(() => runQuitFlow({
        activeUpdate: scenario.activeUpdate ? create() : null,
        startQuit: () => {
          if (scenario.startFails) throw new Error(scenario.startFails)
          return create()
        },
        forced: () => forced,
        client,
        clearIntent: () => {
          if (scenario.clearFails) throw new Error("disco lleno")
          cleared++
        },
        log: (line) => trace.logs.push(line),
        onRun: (run) => running.push(run ? "run" : "none"),
      }), (line) => trace.logs.push(line))
      await delay(20)
      void fake
      results.push({ ...trace, decision, cleared, running })
    }
    return results
  },

  async reconcile({ scenarios }) {
    const { HubStopClient, reconcileQuitStop } = await load("hub-stop.js")
    const results = []
    for (const scenario of scenarios) {
      const trace = emptyTrace()
      const fake = fakeCore(scenario, trace, {})
      const client = new HubStopClient({ call: fake.call, secret: "drain-secret", log: (line) => trace.logs.push(line) })
      const running = [...scenario.coreRunning]
      let cleared = 0
      const result = await reconcileQuitStop({
        client,
        intent: { source_id: scenario.sourceId, ...(scenario.stopId ? { stop_id: scenario.stopId } : {}) },
        coreRunning: () => (running.length > 1 ? running.shift() : running[0]),
        clearIntent: () => { cleared++ },
        log: (line) => trace.logs.push(line),
        sleep: async () => {},
      })
      results.push({ calls: trace.calls, logs: trace.logs, cleared, removed: result === "cleared" })
    }
    return results
  },

  async views({ views, now, running }) {
    const stop = await load("hub-stop.js")
    const intent = await load("stop-intent.js")
    return views.map((body) => {
      const view = stop.parseStopView(body)
      if (!view) return null
      const phase = stop.quitPhaseOf(view, now)
      return {
        ids: [view.stopId, view.sourceId, view.transactionId, view.targetVersion, view.retryNotBefore, view.reason],
        flags: [view.backupPending, view.ready, view.forced],
        report: stop.stopReportOf(view),
        reasons: stop.stopReasons(view),
        phase: [phase.phase, phase.remainingMs],
        countdown: stop.formatCountdown(phase.remainingMs),
        terminal: stop.isTerminalStop(view),
        rebuilt: intent.intentFromActiveStop(view, running, process.platform),
      }
    })
  },

  async intents({ values, versions, journals, outcomes, now }) {
    const intent = await load("stop-intent.js")
    const parsed = values.map((value) => {
      const found = intent.parseStopIntent(value)
      if (!found) return null
      return {
        intent: found,
        cooldown: intent.cooldownUntilMs(found),
        opens: versions.map((version) => intent.intentOpensCore(found, version)),
        startup: versions.flatMap((version) => journals.map((journal) => intent.startupTransactionFor(found, journal, version))),
        failed: versions.map((version) => intent.withInstallerFailure(found, version)),
      }
    })
    const without = journals.map((journal) => intent.startupTransactionFor(null, journal, versions[0]))
    const cooldowns = outcomes.map((retry) => intent.cooldownAfter(retry === null
      ? { kind: "cancelled", view: null }
      : { kind: "postponed", view: { retryNotBefore: retry } }, now))
    return { parsed, without, cooldowns }
  },

  async probes({ pids }) {
    const { processStartTime, probeProcessStart } = await load("update-rollback.js")
    const { coreStartTime } = await load("process-identity.js")
    const results = []
    for (const pid of pids) {
      results.push({ start: await processStartTime(pid), probe: await probeProcessStart(pid), core: await coreStartTime(pid) })
    }
    return results
  },

  async store({ cases }) {
    const intent = await load("stop-intent.js")
    const results = []
    for (const scenario of cases) {
      let stored = scenario.stored
      let failures = scenario.failures ?? 0
      let lost = scenario.lost ?? 0
      const logs = []
      const store = {
        readStopIntent: () => stored,
        writeStopIntent: (next) => {
          if (failures > 0) { failures--; throw new Error("disco lleno") }
          if (lost > 0) { lost--; return }
          stored = next
        },
        clearStopIntent: () => { stored = null },
      }
      let result
      if (scenario.op === "mark") result = intent.markInstallerRecovery(store, scenario.transaction, "1.9.0", (line) => logs.push(line))
      if (scenario.op === "clear") result = intent.clearIntentIfSame(store, scenario.admitted)
      if (scenario.op === "before") {
        try {
          await intent.nsisBeforeCommit({ revalidate: async () => { if (scenario.invalid) throw new Error("instalador cambiado") },
            store, transactionId: scenario.transaction, version: "1.9.0", log: (line) => logs.push(line) })
          result = null
        } catch (error) { result = message(error) }
      }
      results.push({ result, stored, logs })
    }
    return results
  },

  async supervisor({ cases }) {
    const { CoreSupervisor } = await load("supervisor.js")
    const results = []
    for (const scenario of cases) {
      const trace = { events: [], logs: [] }
      const supervisor = new CoreSupervisor({
        command: scenario.command,
        args: scenario.args,
        // JSON has no `undefined`, which is how a variable is taken away.
        env: Object.fromEntries(
          Object.entries(scenario.env ?? {}).map(([name, value]) => [name, value ?? undefined]),
        ),
        ...scenario.options,
      })
      supervisor.on("state", (state) => trace.events.push(`state ${state}`))
      supervisor.on("exit", (code, signal) => trace.events.push(`exit ${code ?? "-"} ${signal ?? "-"}`))
      supervisor.on("error", (error) => trace.events.push(`error ${error.message}`))
      supervisor.on("log", (line) => trace.logs.push(line))
      let release
      for (const [step, value] of scenario.steps) {
        if (step === "start") supervisor.start()
        if (step === "stop") await supervisor.stop()
        if (step === "hold") release = supervisor.hold()
        if (step === "release") release()
        if (step === "sleep") await delay(value)
        if (step === "state") while (supervisor.state !== value) await delay(5)
        if (step === "log") while (!trace.logs.includes(value)) await delay(5)
      }
      await delay(50)
      results.push({ events: trace.events, logs: trace.logs.sort() })
    }
    return results
  },

  async session({ baseUrl, bootstrap, timeout, failedAfter }) {
    const { waitForDesktopSession } = await load("session.js")
    const shown = []
    let asked = 0
    try {
      const token = await waitForDesktopSession(baseUrl, bootstrap, () => failedAfter !== null && ++asked > failedAfter, timeout,
        async (state) => { shown.push(state) })
      return { token, error: null, shown }
    } catch (error) {
      return { token: null, error: message(error), shown }
    }
  },

  async runtime({ steps }) {
    const runtime = await load("gateway-runtime.js")
    const results = []
    for (const step of steps) {
      try {
        if (step.op === "ensure") {
          results.push({ ok: await runtime.ensureGatewayRuntime(step.options) })
        } else if (step.op === "collect") {
          results.push({ ok: await runtime.collectRuntimes({ ...step.options, executable: "x", appName: "x" }) })
        } else if (step.op === "state") {
          results.push({ ok: await runtime.readRuntimeState(step.options.stateDir) })
        } else {
          results.push({ ok: runtime.launcherScript(step.options.appName, step.options.executable) })
        }
      } catch (error) {
        results.push({ error: message(error) })
      }
    }
    return results
  },

  async layout({ configHome, appName, executable, resources }) {
    const autostart = await load("autostart.js")
    const paths = await load("paths.js")
    const context = { isPackaged: true, resourcesPath: resources, repoRoot: "/unused", appDir: "/unused" }
    return {
      desktop: autostart.linuxDesktopEntry(appName, executable),
      autostart: autostart.linuxAutostartPath(configHome),
      console: paths.rendererIndex(context),
      icons: ["darwin", "win32", "linux"].map((platform) => paths.iconFor(context, platform)),
    }
  },
}

process.stdout.write(JSON.stringify(await modes[input.mode](input)) + "\n")
process.exit(0)
