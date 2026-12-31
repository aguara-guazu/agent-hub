#!/usr/bin/env node
/**
 * Opens an installed app with data of its own and waits until its page listens.
 * Usage: node packaging/check.mjs <program>
 */
import { spawn, spawnSync } from "node:child_process"
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs"
import { createServer } from "node:net"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import { setTimeout as wait } from "node:timers/promises"

const program = resolve(process.argv[2])
const own = mkdtempSync(join(tmpdir(), "agenthub-check-"))
const port = await new Promise(done => {
  const server = createServer().listen(0, "127.0.0.1", () => {
    const { port } = server.address()
    server.close(() => done(port))
  })
})
const env = {
  ...process.env,
  HOME: own,
  USERPROFILE: own,
  AGENTHUB_DESKTOP_STATE_DIR: join(own, "data"),
  AGENTHUB_HUB_PORT: String(port),
  AGENTHUB_MEMORY_WORKER: "0",
  AGENTHUB_NO_AUTO_UPDATE: "1",
  AGENTHUB_STARTER_CATALOG: "0",
}

const bridge = spawnSync(program, ["--agenthub-headless", "--help"], { encoding: "utf8", env })
if (bridge.status !== 0 || !bridge.stdout.includes("gateway")) {
  console.error(bridge.error ?? "", bridge.stdout, bridge.stderr)
  throw new Error(`The bridge ended with ${bridge.status}`)
}

const app = spawn(program, ["--hidden"], { env, stdio: "inherit" })
const ended = new Promise(done => app.once("exit", (code, signal) => done({ code, signal })))
const logs = join(own, "data", "logs")
const read = () => (existsSync(logs) ? readdirSync(logs).map(name => readFileSync(join(logs, name), "utf8")).join("") : "")
const limit = Date.now() + 90_000
let gone = null
ended.then(how => { gone = how })
while (!read().includes("renderer escuchando") && !gone && Date.now() < limit) await wait(500)
const listened = !gone && read().includes("renderer escuchando")
app.kill()
const last = await Promise.race([ended, wait(60_000, { signal: "none" })])
console.log(read())
rmSync(own, { recursive: true, force: true, maxRetries: 20, retryDelay: 500 })
if (!listened) throw new Error(`The app did not open: ${JSON.stringify(gone)}`)
if (last.signal === "none") throw new Error("The app did not end")
console.log(`opened and ended with ${JSON.stringify(last)}`)
process.exit(0)
