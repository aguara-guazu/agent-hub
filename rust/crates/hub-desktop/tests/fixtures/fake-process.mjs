#!/usr/bin/env node
// Stands for agenthub-core, or for agenthub-daemon with the argument `daemon`, and writes what it
// sees to the trace of the scenario.
import { createHmac } from "node:crypto"
import { appendFileSync, readFileSync, writeSync } from "node:fs"
import { createServer } from "node:http"
import { join } from "node:path"

const role = process.argv[2] === "daemon" ? "daemon" : "core"
const state = join(process.env.AGENTHUB_LOG_DIR, "..")
// On Windows this runs below the program that the supervisor started.
const pid = process.platform === "win32" ? process.ppid : process.pid
const record = (...entry) => appendFileSync(join(state, "trace"), `${JSON.stringify([role, ...entry])}\n`)

let ended = false
const end = () => {
  if (ended) return
  ended = true
  record("stop")
  process.exit(0)
}
process.on("SIGTERM", end)
process.stdin.on("end", end)
process.stdin.resume()

if (role === "daemon") {
  record("start")
} else {
  serve()
}

function serve() {
  const scenario = JSON.parse(readFileSync(join(state, "scenario.json"), "utf8"))
  record("start", process.env.AGENTHUB_PREVIOUS_STOP_SOURCE ?? null)
  if (scenario.dies) {
    ended = true
    writeSync(2, "uno Error al abrir\ndos Exception sin atrapar\ntres falló la base\ncuatro fallo del puerto\ncinco sin problema\n")
    // Both supervisors read the output beside telling the exit: the output goes first.
    setTimeout(() => process.exit(1), 250)
    return
  }
  const bootstrap = process.env.AGENTHUB_DESKTOP_BOOTSTRAP_TOKEN
  const queues = scenario.routes ?? {}
  let upgrade = scenario.upgrade
    ? { phase: "migrating", progress: 0.5, revision: 1, elapsed: 1, remaining: null, error: scenario.upgrade, status: 1, pid }
    : null
  let source = ""

  const server = createServer((request, response) => {
    let text = ""
    request.on("data", (chunk) => { text += chunk })
    request.on("end", () => {
      const answer = (status, body) => {
        response.writeHead(status, { "Content-Type": "application/json", Connection: "close" })
        response.end(JSON.stringify(body))
      }
      const path = request.url.split("?")[0]
      if (path === "/health") {
        const proof = upgrade && createHmac("sha256", bootstrap).update(JSON.stringify(upgrade)).digest("hex")
        return answer(200, { service: "agenthub-control-plane", ...(upgrade ? { upgrade, proof } : {}) })
      }
      let body = null
      try { body = JSON.parse(text) } catch {}
      record("request", request.method, path, path.startsWith("/api/internal/") ? body : null)
      source = body?.source_id ?? source
      const queue = queues[path]
      if (!queue) {
        if (path === "/api/auth/desktop-session") return answer(200, { access_token: "token" })
        return answer(404, { error: "sin guion" })
      }
      const step = queue.length > 1 ? queue.shift() : queue[0]
      if (step.upgraded) upgrade = null
      const given = JSON.parse(JSON.stringify(step.body ?? {}).replace("$source", source))
      answer(step.status ?? 200, given)
      if (step.exit) setTimeout(end, 100)
    })
  })
  server.listen(Number(process.env.AGENTHUB_HUB_PORT), "127.0.0.1")
}
