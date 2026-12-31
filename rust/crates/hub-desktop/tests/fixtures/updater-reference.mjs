// Runs the updater of desktop/dist over one scenario read from stdin and prints what it did.
import { existsSync, mkdirSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs"
import { basename, join } from "node:path"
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

/** The commands of macOS and the installers, answered as the scenario says. */
function tools(script, calls) {
  return async (command, args) => {
    calls.push([command, ...args])
    const name = basename(command)
    const fail = (tool) => { if (script.fail === tool) throw new Error(`Command failed: ${tool}`) }
    if (name === "lipo") {
      const helper = args[1] === script.helper
      return { stdout: `${helper ? script.helperArchs : script.archs}\n` }
    }
    if (name === "codesign") { fail(args.includes("--deep") ? "bundle-codesign" : "helper-codesign"); return { stdout: "" } }
    if (name === "ls") return { stdout: script.listing }
    if (name === "ditto") {
      mkdirSync(join(args[1], "Contents", "MacOS"), { recursive: true })
      fail("ditto")
      return { stdout: "" }
    }
    if (name === "plutil") return { stdout: JSON.stringify(script.info) }
    if (name === "rm") { rmSync(args[1], { recursive: true, force: true }); return { stdout: "" } }
    if (name.startsWith("powershell")) { fail("powershell"); return { stdout: script.pids } }
    fail(name)
    return { stdout: "" }
  }
}

async function scenario(spec) {
  const { AutoUpdater } = await load("updater.js")
  const { setActiveLanguage } = await load("i18n.js")
  setActiveLanguage(spec.language)
  // The mount point of the reference comes from os.tmpdir() and not from its tmpDir option.
  process.env.TMPDIR = spec.options.temporary
  const logs = [], progress = [], calls = [], spawned = []
  const options = spec.options
  const updater = new AutoUpdater({
    currentVersion: options.current,
    platform: options.platform,
    arch: options.arch,
    execPath: options.executable,
    env: {
      ...(options.appimage === null ? {} : { APPIMAGE: options.appimage }),
      ...(options.noAutoUpdate ? { AGENTHUB_NO_AUTO_UPDATE: "1" } : {}),
    },
    bundleId: "io.craftech.agenthub",
    enabled: options.enabled,
    apiBase: options.apiBase,
    tmpDir: options.temporary,
    minAssetBytes: options.minBytes,
    downloadTimeoutMs: options.timeoutMs,
    downloadIdleTimeoutMs: options.idleMs,
    log: (line) => logs.push(line),
    onProgress: (found) => progress.push(found),
    run: tools(spec.tools, calls),
    spawnFn: (command, args) => { spawned.push([command, ...args]) },
    swapHelper: () => spec.tools.helper,
    newTransactionId: () => "lq3x9-0a1b2c3d",
    ...(spec.trust ? { trust: { current: () => spec.trust.set, requireSignature: () => spec.trust.require } } : {}),
    ...(spec.gate
      ? {
          gate: {
            isEnabled: () => spec.gate.enabled,
            allows: (candidate, current, digest) => (digest === null ? spec.gate.version : spec.gate.digest),
          },
        }
      : {}),
  })
  const results = []
  let status
  for (const step of spec.steps) {
    calls.length = 0
    let result
    try {
      if (step === "check") {
        status = await updater.check()
        result = { ok: structuredClone(status) }
        if (status.state === "downloaded") result.content = readFileSync(status.path).toString("base64")
      } else if (step === "prepare") {
        const prepared = await updater.prepare(status)
        result = { ok: prepared, update: structuredClone(status) }
      } else if (step === "apply") {
        result = { ok: await updater.apply(status) }
      } else if (step === "tamper") {
        writeFileSync(status.path, Buffer.alloc(status.size))
        result = { ok: null }
      } else if (step === "later") {
        const real = Date.now
        Date.now = () => real() + 2 * 3_600_000
        result = { ok: null }
      } else if (step === "bridges") {
        const count = await updater.bridgesAtRisk()
        result = { ok: Number.isFinite(count) ? count : null }
      } else if (step === "cleanup") {
        await updater.cleanup()
        result = { ok: readdirSync(options.temporary).sort() }
      }
    } catch (error) { result = { error: message(error) } }
    results.push({ result, calls: [...calls] })
  }
  return { strategy: updater.strategy, results, logs, progress, spawned }
}

/** Timers and the clock of the scenario: nothing waits for real. */
function virtualClock() {
  let now = 1_000_000
  let order = 0
  const timers = new Map()
  globalThis.setTimeout = (run, delay = 0) => {
    const id = ++order
    timers.set(id, { run, at: now + delay, id })
    return { id, unref() {} }
  }
  globalThis.clearTimeout = (timer) => { if (timer) timers.delete(timer.id) }
  Date.now = () => now
  // Reading a body takes turns of the real loop, which the virtual timers leave alone.
  const settle = async () => {
    for (let turn = 0; turn < 5; turn++) await new Promise((resolve) => setImmediate(resolve))
  }
  return {
    now: () => now - 1_000_000,
    async advance(until) {
      await settle()
      for (;;) {
        const next = [...timers.values()].sort((a, b) => a.at - b.at || a.id - b.id)[0]
        if (!next || next.at > 1_000_000 + until) break
        timers.delete(next.id)
        now = next.at
        next.run()
        await settle()
      }
      now = 1_000_000 + until
    },
  }
}

const modes = {
  async download({ url, target, expected, minBytes }) {
    const { downloadAsset } = await load("updater.js")
    const { setActiveLanguage } = await load("i18n.js")
    setActiveLanguage("es")
    try {
      await downloadAsset(url, target, { expectedBytes: expected, minBytes, allowUrl: () => true })
      return { error: null, left: existsSync(target) }
    } catch (error) { return { error: message(error), left: existsSync(target) } }
  },

  async updater({ scenarios }) {
    const out = []
    for (const spec of scenarios) out.push(await scenario(spec))
    return out
  },

  async pure({ loopback, feeds, downloads, strategies, args, reasons, overrides, texts, locales }) {
    const { resolveLanguage, setActiveLanguage, t } = await load("i18n.js")
    const updater = await load("updater.js")
    const report = await load("update-report.js")
    const silent = await load("silent-updates.js")
    return {
      loopback: loopback.map((value) => updater.isLoopbackUrl(value)),
      feeds: feeds.map(({ apiBase, repo }) => {
        const logs = []
        const feed = updater.resolveFeed({ apiBase: apiBase ?? undefined, repo: repo ?? undefined }, (line) => logs.push(line))
        return [feed.apiBase, feed.repo, feed.loopback, logs]
      }),
      downloads: downloads.map(({ url, apiBase, loopback: local }) => updater.isTrustedDownload(new URL(url), { apiBase, repo: "r", loopback: local })),
      strategies: strategies.map(({ platform, executable, appimage }) => {
        const strategy = updater.detectStrategy({ platform, execPath: executable, env: appimage === null ? {} : { APPIMAGE: appimage } })
        return [strategy, updater.assetNameFor(strategy, "arm64"), updater.assetNameFor(strategy, "x64"), updater.bundlePathFrom(executable)]
      }),
      args: args.map((list) => [silent.hiddenUpdateLaunch(list), silent.updateRelaunchArgs(list)]),
      reasons: reasons.map((list) => report.postponedLine(list)),
      overrides: overrides.map((check) => report.overrideIsSafe(check)),
      locales: locales.map(([preference, locale]) => resolveLanguage(preference, locale ?? undefined)),
      texts: ["es", "en"].map((language) => {
        setActiveLanguage(language)
        return texts.map(([key, params]) => t(`updater.${key}`, params))
      }),
    }
  },

  async silent({ runs }) {
    const clock = virtualClock()
    const { SilentUpdates } = await load("silent-updates.js")
    const out = []
    for (const run of runs) {
      const start = clock.now()
      const events = []
      const at = () => clock.now() - start
      let check = 0, apply = 0, enabled = 0
      const silent = new SilentUpdates({
        check: async () => {
          const answer = run.checks[check++] ?? "disabled"
          events.push([at(), "check", answer])
          if (answer === "throw") throw new Error("boom")
          if (answer === "failed") return { state: "failed", version: "1.0.0", error: "fallo" }
          if (answer === "available") return { state: "available", version: "2.0.0", page: "p" }
          if (answer === "up-to-date") return { state: "up-to-date", version: "1.0.0" }
          if (answer === "downloaded") return { state: "downloaded", version: "2.0.0", path: "p", strategy: "dmg" }
          return { state: "disabled" }
        },
        apply: async () => {
          const answer = run.applies[apply++] ?? "done"
          events.push([at(), "apply", answer])
          if (answer === "throw") throw new Error("boom")
          if (answer === "bridges") return "mcp_bridges"
          return answer === "done"
        },
        log: (line) => events.push([at(), "log", line]),
        enabled: () => run.enabled[enabled++] ?? true,
      })
      silent.start()
      for (const [when, what] of run.actions) {
        await clock.advance(start + when)
        if (what === "stop") silent.stop()
        else silent.trigger(what)
      }
      await clock.advance(start + run.until)
      silent.stop()
      out.push(events)
    }
    return out
  },

  async hints({ runs }) {
    const clock = virtualClock()
    const { UpdateHintListener } = await load("update-hint.js")
    const out = []
    for (const run of runs) {
      const start = clock.now()
      const events = []
      const at = () => clock.now() - start
      let answered = 0, ready = 0
      const listener = new UpdateHintListener({
        open: async (signal, query) => {
          events.push([at(), "open", query])
          const answer = run.answers[answered++]
          if (!answer) return new Promise(() => {})
          if (answer.status === 0) throw new Error("fetch failed")
          return new Response(answer.status === 204 ? null : answer.body, { status: answer.status })
        },
        onHint: () => events.push([at(), "hint"]),
        ready: () => run.ready[ready++] ?? true,
        random: () => run.random,
      })
      listener.start()
      await clock.advance(start + run.until)
      listener.stop()
      out.push(events)
    }
    return out
  },
}

// The pipe is drained before the exit, which drops the pending timers.
process.stdout.write(JSON.stringify(await modes[input.mode](input)), () => process.exit(0))
