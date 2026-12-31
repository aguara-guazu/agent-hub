// Runs the recovery, the drain client, the health confirmation and the probe of desktop/dist over
// what is read from stdin and prints what each one did.
import { readFileSync, rmSync, writeFileSync } from "node:fs"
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

const message = (error) => (error instanceof Error ? error.message : String(error))

const settle = async () => {
  for (let turn = 0; turn < 20; turn++) await new Promise((resolve) => setImmediate(resolve))
}

/** Timers and the clock of a scenario: nothing waits for real. */
function virtualClock() {
  const origin = 1_700_000_000_000
  let now = origin
  let order = 0
  const timers = new Map()
  const add = (run, delay, every) => {
    const id = ++order
    timers.set(id, { run, at: now + delay, id, every })
    return { id, unref() {} }
  }
  const real = { setTimeout: globalThis.setTimeout, setInterval: globalThis.setInterval, clearTimeout: globalThis.clearTimeout, clearInterval: globalThis.clearInterval, now: Date.now }
  globalThis.setTimeout = (run, delay = 0) => add(run, delay)
  globalThis.setInterval = (run, delay) => add(run, delay, delay)
  globalThis.clearTimeout = globalThis.clearInterval = (timer) => { if (timer) timers.delete(timer.id) }
  Date.now = () => now
  return {
    elapsed: () => now - origin,
    async advance(until) {
      await settle()
      for (;;) {
        const next = [...timers.values()].sort((a, b) => a.at - b.at || a.id - b.id)[0]
        if (!next || next.at > origin + until) break
        if (next.every) next.at += next.every
        else timers.delete(next.id)
        now = next.every ? next.at - next.every : next.at
        next.run()
        await settle()
      }
      now = origin + until
    },
    restore() { Object.assign(globalThis, { setTimeout: real.setTimeout, setInterval: real.setInterval, clearTimeout: real.clearTimeout, clearInterval: real.clearInterval }); Date.now = real.now },
  }
}

const modes = {
  async recover({ scenarios }) {
    const { recoverTransaction } = await load("update-recovery.js")
    const out = []
    for (const spec of scenarios) {
      const logs = []
      try {
        const result = await recoverTransaction({
          stateDir: spec.stateDir,
          updateDir: spec.updateDir,
          installed: spec.installed,
          version: spec.version,
          pid: spec.pid,
          isAlive: (identity) => spec.alive.includes(identity.pid),
          log: (line) => logs.push(line),
          removeTree: async (path) => {
            if (spec.remove === "throws") throw new Error("EPERM")
            if (spec.remove !== "nothing") rmSync(path, { recursive: true, force: true })
          },
        })
        out.push({ result, logs })
      } catch (error) { out.push({ error: message(error), logs }) }
    }
    return out
  },

  async lease({ scenarios }) {
    const lease = await load("update-lease.js")
    const out = []
    for (const spec of scenarios) {
      const events = []
      let now = 0, answered = 0, asked = 0
      const client = new lease.DrainClient({
        call: async (path, init) => {
          events.push(["call", init.method, path, Object.entries(init.headers), init.body ?? null])
          const answer = spec.answers[answered++] ?? { status: 0, body: "" }
          if (answer.status === 0) throw new Error("fetch failed")
          return new Response(answer.body, { status: answer.status })
        },
        secret: "secret-of-the-test",
        log: (line) => events.push(["log", line]),
        core: { pid: spec.pid ?? undefined, state: spec.running ? "running" : "stopped" },
        startTimeOf: async () => spec.starts[Math.min(asked++, spec.starts.length - 1)],
        now: () => now,
        sleep: async (ms) => { now += ms },
      })
      let held = null
      const results = []
      for (const step of spec.steps) {
        if (step === "acquire") {
          const found = await client.acquire()
          if (found.lease) { held = found.lease; results.push({ ...found.lease }) } else results.push(found)
        } else if (step === "confirm" || step === "commit") {
          try {
            const found = step === "confirm" ? await client.confirm(held, "intercambiar") : await client.commit(held)
            results.push({ ok: found ?? null, deadline: held.deadline })
          } catch (error) { results.push({ error: message(error), deadline: held.deadline }) }
        } else if (step === "cancel") { await client.cancel(held); results.push(null) }
        else if (step === "pending") { await client.cancelPending(); results.push(null) }
        else if (step === "admit") results.push(await client.admitStartup("lq3x9-0a1b2c3d"))
        else if (step === "held") results.push(client.held(held))
        else if (step.startsWith("wait ")) { now += Number(step.slice(5)); results.push(null) }
      }
      out.push({ results, events })
    }
    return out
  },

  async stable({ runs }) {
    const clock = virtualClock()
    const { whenStablyHealthy } = await load("update-rollback.js")
    const out = []
    for (const run of runs) {
      const start = clock.elapsed()
      const events = []
      const at = () => clock.elapsed() - start
      let asked = 0
      const stop = whenStablyHealthy({
        healthy: async () => {
          const answer = run.answers[Math.min(asked++, run.answers.length - 1)]
          events.push([at(), answer])
          if (answer === "throws") throw new Error("boom")
          if (answer === "slow") { await new Promise((resolve) => setTimeout(resolve, 5_000)); return true }
          return answer === "yes"
        },
      }, () => { events.push([at(), "healthy"]) })
      for (const [when, what] of run.actions) {
        await clock.advance(start + when)
        if (what === "stop") stop()
      }
      await clock.advance(start + run.until)
      stop()
      out.push(events)
    }
    clock.restore()
    return out
  },

  async confirm({ scenarios }) {
    const { confirmWhenHealthy } = await load("update-rollback.js")
    const { readTransaction } = await load("update-transaction.js")
    const clock = virtualClock()
    const out = []
    for (const spec of scenarios) {
      const events = []
      const transaction = readTransaction(spec.updateDir).tx
      try {
        const stop = confirmWhenHealthy({
          updateDir: spec.updateDir,
          transaction,
          pid: spec.app.pid,
          startTime: spec.app.start,
          healthy: () => true,
          discardBackup: async () => {
            events.push("discard")
            if (spec.fail === "discard") throw new Error("no se pudo borrar")
          },
          onConfirmed: () => {
            events.push("confirmed")
            if (spec.fail === "confirmed") throw new Error("sin claves")
          },
          onCompleted: () => events.push("completed"),
          log: (line) => events.push(line),
        })
        await clock.advance(clock.elapsed() + 120_000)
        stop()
        out.push({ events })
      } catch (error) { out.push({ events, error: message(error) }) }
    }
    clock.restore()
    return out
  },

  async legacy({ scenarios }) {
    const { closeLegacyRollback, processStartTime } = await load("update-rollback.js")
    const out = []
    for (const spec of scenarios) {
      // The new app of this scenario is the process that runs it.
      if (spec.own) {
        const file = join(spec.updateDir, "transaction.json")
        const journal = JSON.parse(readFileSync(file, "utf8"))
        journal.new_app = { pid: process.pid, start: await processStartTime(process.pid) }
        writeFileSync(file, JSON.stringify(journal))
      }
      try {
        const result = await closeLegacyRollback({
          updateDir: spec.updateDir,
          stateDir: spec.stateDir,
          installed: spec.installed,
          version: spec.version,
          expectedId: spec.expected ?? undefined,
          runtimeReady: async () => spec.ready,
        })
        out.push({ result })
      } catch (error) { out.push({ error: message(error) }) }
    }
    return out
  },

  async probe({ scenarios }) {
    const { probeMemoryMcp } = await load("update-probe.js")
    const out = []
    for (const spec of scenarios) out.push(await probeMemoryMcp(spec))
    return out
  },
}

process.stdout.write(JSON.stringify(await modes[input.mode](input)), () => process.exit(0))
