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
  const server = createServer((request, response) => {
    response.setHeader("content-type", "application/json")
    response.setHeader("cache-control", "no-store")
    response.setHeader("connection", "close")
    if (request.method === "GET" && request.url === "/health") {
      state.elapsed = Math.floor((Date.now() - started) / 1000)
      state.remaining = state.progress < 5 || state.error ? null : Math.ceil(state.elapsed * (100 - state.progress) / state.progress)
      const proof = createHmac("sha256", settings.desktopBootstrapToken).update(JSON.stringify(state)).digest("hex")
      response.end(JSON.stringify({ service: "agenthub-control-plane", status: "upgrading", upgrade: state, proof }))
      return
    }
    response.writeHead(state.status, { "retry-after": "5", "x-agenthub-draining": "1" })
    response.end(JSON.stringify({ detail: state.error ?? "Agent Hub está actualizando tus datos. Volvé a intentarlo en unos minutos." }))
  })
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject)
    server.listen(port, host, resolve)
  })
  await new Promise<void>(resolve => {
    const worker = new Worker(new URL("./upgrade-worker.js", import.meta.url), {
      workerData: { directory, databasePath: settings.databasePath },
    })
    let work = "", last = "", done = false
    // Long SQLite statements execute in native code. Count changes to the
    // private database and its journals, never the passage of time.
    const timer = setInterval(() => {
      if (!work) return
      const stamp = ["", "-wal", "-journal"].map(suffix => {
        const info = statSync(work + suffix, { throwIfNoEntry: false })
        return info && [info.size, info.mtimeMs]
      })
      const value = JSON.stringify(stamp)
      if (value !== last) { last = value; state.revision++ }
    }, 1000)
    worker.on("message", event => {
      if (event.done) done = true
      else if (event.error) { state.error = event.error; state.status = event.status }
      else {
        state.phase = event.phase
        state.progress = event.progress
        work = event.work
        state.revision++
      }
    })
    worker.on("error", () => { done = false })
    worker.once("exit", code => {
      clearInterval(timer)
      if (done && !code) resolve()
      else state.error ??= "Se interrumpió la actualización. Volvé a intentarlo."
    })
  })
  await new Promise<void>(resolve => { server.close(() => resolve()); server.closeAllConnections() })
}
