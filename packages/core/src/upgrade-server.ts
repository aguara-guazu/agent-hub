import { createHmac } from "node:crypto"
import { createServer } from "node:http"
import { dirname, join } from "node:path"
import { statSync } from "node:fs"
import { Worker } from "node:worker_threads"
import type { UpgradeStatus } from "@agenthub/shared"
import { needsStartupUpgrade } from "@agenthub/memory"
import type { Settings } from "./config.js"

// No Hub databases, routes or background writers are opened until publication.
export async function serveUpgrade(host: string, port: number, settings: Settings) {
  if (!settings.localMode) return
  const directory = process.env.AGENTHUB_MEMORY_DIR || join(dirname(settings.databasePath), "memory")
  if (!needsStartupUpgrade(directory)) return
  const started = Date.now()
  const state: UpgradeStatus = { phase: "Preparando el respaldo", progress: 1, revision: 1, elapsed: 0,
    remaining: null, error: null, status: 503, pid: process.pid }
  let retry: (() => void) | undefined
  const server = createServer((request, response) => {
    response.setHeader("content-type", "application/json")
    response.setHeader("cache-control", "no-store")
    response.setHeader("connection", "close")
    if (request.method === "POST" && request.url === "/api/internal/upgrade-retry" && retry &&
        settings.desktopBootstrapToken && request.headers.authorization === "Bearer " + settings.desktopBootstrapToken) {
      const resume = retry
      retry = undefined
      resume()
      response.writeHead(202).end()
      return
    }
    if (request.method === "GET" && request.url === "/health") {
      state.elapsed = Math.floor((Date.now() - started) / 1000)
      state.remaining = state.progress < 5 || state.error ? null : Math.ceil(state.elapsed * (100 - state.progress) / state.progress)
      const proof = createHmac("sha256", settings.desktopBootstrapToken).update(JSON.stringify(state)).digest("hex")
      response.end(JSON.stringify({ service: "agenthub-control-plane", status: "upgrading", upgrade: state, proof }))
      return
    }
    response.writeHead(state.status, { "retry-after": "5", "x-agenthub-draining": "1", "x-agenthub-upgrading": "1" })
    response.end(JSON.stringify({ detail: state.error ?? "Agent Hub está actualizando tus datos. Volvé a intentarlo en unos minutos." }))
  })
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject)
    server.listen(port, host, resolve)
  })
  const attempt = () => new Promise<boolean>(resolve => {
    const worker = new Worker(new URL("./upgrade-worker.js", import.meta.url), {
      workerData: { directory, databasePath: settings.databasePath },
    })
    let work = "", last = "", done = false, error = "", retryable = false
    // Worker.cpuUsage() waits for the worker event loop, which a synchronous
    // SQLite scan cannot service. Until Fastify starts this process only runs
    // the upgrade and this HTTP listener. Exclude the listener's own CPU.
    const backgroundCPU = () => {
      const total = process.cpuUsage()
      const local = (process as NodeJS.Process & { threadCpuUsage?: () => NodeJS.CpuUsage }).threadCpuUsage?.()
      return total.user + total.system - (local ? local.user + local.system : 0)
    }
    // CPU may extend the desktop's one-minute idle deadline for at most
    // nine minutes per phase. File changes do not reset this allowance.
    const cpuWindow = 9 * 60_000
    let cpu = backgroundCPU(), cpuUntil = performance.now() + cpuWindow
    const timer = setInterval(() => {
      if (!work) return
      const stamp = ["", "-wal", "-journal"].map(suffix => {
        try {
          const info = statSync(work + suffix, { throwIfNoEntry: false })
          return info && [info.size, info.mtimeMs]
        } catch { return null }
      })
      const value = JSON.stringify(stamp)
      if (value !== last) {
        last = value
        state.revision++
      }
      const next = backgroundCPU()
      if (next - cpu >= 50_000 && performance.now() < cpuUntil) state.revision++
      cpu = next
    }, 1000)
    worker.on("message", event => {
      if (event.done) done = true
      else if (event.error) { error = event.error; state.status = event.status; retryable = event.retryable }
      else {
        if (state.phase !== event.phase) cpuUntil = performance.now() + cpuWindow
        state.phase = event.phase
        state.progress = event.progress
        work = event.work
        state.revision++
      }
    })
    worker.on("error", () => { done = false })
    worker.once("exit", code => {
      clearInterval(timer)
      if (done && !code) return resolve(true)
      if (retryable && failures < 2) {
        state.phase = "Esperando para volver a intentar"
        setTimeout(() => resolve(false), 2000 * 2 ** failures++)
      } else {
        state.error = error || "Se interrumpió la actualización. Volvé a intentarlo."
        state.phase = "No se completó la actualización"
        state.revision++
        retry = () => { failures = 0; resolve(false) }
      }
    })
  })
  let failures = 0
  while (!await attempt()) {
    state.revision++
    state.error = null
    state.status = 503
    state.progress = 1
    state.phase = "Preparando el respaldo"
  }
  await new Promise<void>(resolve => { server.close(() => resolve()); server.closeAllConnections() })
}
