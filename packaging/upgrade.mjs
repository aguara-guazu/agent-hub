#!/usr/bin/env node
/**
 * Fills an installed version with data and agents, installs another one over it while it runs, and compares.
 * It uses the home and the data of whoever runs it: only for a machine that is thrown away.
 * Usage: node packaging/upgrade.mjs <old program> <installer> [program that the installer leaves]
 * An `.AppImage` takes the place of the old one, as the updater does; any other installer is run with the
 * arguments of the updater.
 */
import { execFileSync, spawn } from "node:child_process"
import { createHmac } from "node:crypto"
import { chmodSync, copyFileSync, existsSync, mkdirSync, openSync, readFileSync, readdirSync, renameSync, writeFileSync } from "node:fs"
import { homedir, tmpdir } from "node:os"
import { basename, dirname, join, resolve } from "node:path"
import { DatabaseSync } from "node:sqlite"
import { setTimeout as wait } from "node:timers/promises"

if (!process.env.CI) throw new Error("Only for a machine that is thrown away")
const windows = process.platform === "win32"
const old = resolve(process.argv[2])
const installer = resolve(process.argv[3])
const next = process.argv[4] ? resolve(process.argv[4]) : old
const image = installer.endsWith(".AppImage")
const home = homedir()
const data = windows ? join(process.env.APPDATA, "Agent Hub") : join(home, ".config", "Agent Hub")
const env = { ...process.env, AGENTHUB_MEMORY_WORKER: "0", AGENTHUB_NO_AUTO_UPDATE: "1" }
const began = Date.now()
const say = (...what) => console.log(((Date.now() - began) / 1000).toFixed(1).padStart(6), ...what)
const wrong = []
const output = join(tmpdir(), "upgrade-output.txt")
const heard = () => ["ignore", openSync(output, "a"), openSync(output, "a")]
const must = (fine, what) => { say(fine ? "ok   " : "WRONG", what); if (!fine) wrong.push(what) }

for (const folder of [".claude", ".codex", ".gemini"]) mkdirSync(join(home, folder), { recursive: true })
const configs = { claude: join(home, ".claude.json"), codex: join(home, ".codex", "config.toml"), gemini: join(home, ".gemini", "settings.json") }
if (!existsSync(configs.claude)) writeFileSync(configs.claude, "{}\n")
if (!existsSync(configs.codex)) writeFileSync(configs.codex, "model = \"x\"\n")
if (!existsSync(configs.gemini)) writeFileSync(configs.gemini, "{}\n")
const contents = () => Object.fromEntries(Object.entries(configs).map(([name, file]) => [name, readFileSync(file, "utf8")]))

const port = () => (existsSync(join(data, "hub-port")) ? readFileSync(join(data, "hub-port"), "utf8").trim() : "8765")
function token() {
  const db = new DatabaseSync(join(data, "hub.db"), { readOnly: true, timeout: 5000 })
  const { id } = db.prepare("SELECT id FROM users ORDER BY created_at LIMIT 1").get()
  db.close()
  const now = Math.floor(Date.now() / 1000)
  const parts = [{ alg: "HS256" }, { sub: id, iat: now, exp: now + 3600 }].map(part => Buffer.from(JSON.stringify(part)).toString("base64url"))
  const secret = readFileSync(join(data, "jwt.secret"), "utf8").trim()
  return [...parts, createHmac("sha256", secret).update(parts.join(".")).digest("base64url")].join(".")
}
async function ask(what, body) {
  const [method, path] = what.split(" ")
  const headers = { authorization: `Bearer ${token()}`, ...(body ? { "content-type": "application/json" } : {}) }
  const answer = await fetch(`http://127.0.0.1:${port()}${path}`, { method, headers, body: body && JSON.stringify(body), signal: AbortSignal.timeout(30_000) })
  const text = await answer.text()
  try { return [answer.status, JSON.parse(text)] } catch { return [answer.status, text] }
}
const call = (operation, input = {}) => ask("POST /api/memory/call", { operation, input })

async function ready(which) {
  const limit = Date.now() + 90_000
  let last
  while (Date.now() < limit) {
    try {
      last = await ask("GET /api/memory/status")
      if (last[0] === 200 && last[1].ready) return say(`${which} is ready in port ${port()}`)
    } catch (error) { last = error.message }
    await wait(500)
  }
  throw new Error(`${which} is not ready: ${JSON.stringify(last)}`)
}

/** What the person has, as the hub tells it. */
async function kept() {
  const seen = {}
  for (const path of ["/api/modules", "/api/catalog/servers", "/api/catalog/skills", "/api/policy/matrix", "/api/machines", "/api/identity/users", "/api/memory/backups"]) seen[path] = await ask(`GET ${path}`)
  for (const [operation, input] of [["list_entities", { kind: "project" }], ["list_memories", {}], ["list_tasks", {}], ["list_notes", {}], ["task_stats", {}], ["search", { query: "faro" }]]) seen[operation] = await call(operation, input)
  return seen
}

class Bridge {
  constructor(name, config = readFileSync(configs.claude, "utf8")) {
    this.name = name
    const { command, args = [], env: own = {} } = JSON.parse(config).mcpServers.hub
    say(`${name}: ${command} ${args.join(" ")}`)
    this.program = spawn(command, args, { env: { ...env, ...own }, stdio: ["pipe", "pipe", "inherit"] })
    this.waiting = new Map()
    this.program.on("exit", (code, signal) => { say(`${name} ended with ${code ?? signal}`); this.gone = true; for (const done of this.waiting.values()) done(null) })
    this.program.on("error", error => say(name, error.message))
    this.program.stdin.on("error", () => {})
    let left = ""
    this.program.stdout.on("data", part => {
      const lines = (left + part).split("\n")
      left = lines.pop()
      for (const line of lines.filter(Boolean)) { const { id, result, error } = JSON.parse(line); this.waiting.get(id)?.(result ?? error) }
    })
  }
  ask(method, params = {}) {
    if (this.gone) return null
    const id = this.waiting.size + 1
    const answer = new Promise(done => this.waiting.set(id, done))
    this.program.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`)
    return Promise.race([answer, wait(30_000, null)])
  }
  async tools() {
    if (!this.known) {
      this.known = await this.ask("initialize", { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "trial", version: "1" } })
      this.program.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" })}\n`)
    }
    return (await this.ask("tools/list"))?.tools?.length ?? 0
  }
}

const run = (command, args) => { try { return execFileSync(command, args, { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] }).trim() } catch { return "" } }
const running = () => (windows
  ? run("powershell", ["-NoProfile", "-Command", "Get-CimInstance Win32_Process | Where-Object { $_.ExecutablePath -like '*Agent*Hub*' } | ForEach-Object { \"$($_.ProcessId) $($_.ExecutablePath)\" }"])
  : run("ps", ["-eo", "pid=,args="]).split("\n").filter(line => /agent-?hub/i.test(line) && !/upgrade\.mjs|xvfb|dbus-run/.test(line)).join("\n"))
/** Asks the programs that `which` chooses to end, as a session that closes asks all of them, and tells how long all take. */
async function ends(what, which) {
  const from = Date.now()
  const chosen = running().split("\n").filter(line => line && which(line))
  for (const line of chosen) try { process.kill(Number(line.trim().split(" ")[0]), "SIGTERM") } catch { /* It ended with another one. */ }
  while (running() && Date.now() - from < 60_000) await wait(200)
  must(!running(), `${what}: ${chosen.length} asked, nothing left after ${((Date.now() - from) / 1000).toFixed(1)} s ${running()}`)
}
const alive = pid => { try { process.kill(pid, 0); return true } catch { return false } }

function told() {
  console.log(`== output\n${existsSync(output) ? readFileSync(output, "utf8").slice(-6000) : ""}`)
  const logs = join(data, "logs")
  for (const name of readdirSync(logs)) console.log(`== ${name}\n${readFileSync(join(logs, name), "utf8").split("\n").slice(-60).join("\n")}`)
}
process.on("uncaughtException", error => { say(error.stack); say(running()); told(); process.exit(1) })

const first = spawn(old, ["--hidden"], { env, stdio: heard(), detached: true })
first.on("error", error => say("the old version", error.message))
await ready("the old version")
const [, project] = await call("create_entity", { kind: "project", title: "Faro ñandú", data: { description: "Proyecto de la prueba", folders: ["/trabajo/faro"] } })
for (const [operation, input] of [
  ["remember", { key: "color", title: "Color del faro", text: "El faro es blanco y rojo", project_id: project.id }],
  ["save_task", { title: "Pintar el faro", project_id: project.id }],
  ["write_note", { text: "Se compró la pintura", project_id: project.id }],
]) { const [status, answer] = await call(operation, input); must(status === 200, `${operation} answers ${status} ${status === 200 ? "" : JSON.stringify(answer)}`) }
must((await ask("PUT /api/modules/transcriptions", { enabled: false }))[0] === 200, "a module is switched off")
const [backup, made] = await ask("POST /api/memory/backups", {})
say("backup", backup, JSON.stringify(made).slice(0, 200))
for (let turn = 0; turn < 120 && !Object.values(contents()).every(text => /hub/.test(text)); turn += 1) await wait(500)
must(Object.values(contents()).every(text => /hub/.test(text)), "the three clients are connected")
const open = new Bridge("the open bridge")
const tools = await open.tools()
must(tools > 100, `a client sees ${tools} tools`)
await wait(3000)
const before = await kept()
const files = contents()
say(running())

if (image) {
  // The process of the window writes its title over its own variables: those of the hub are what it left to its programs.
  const hub = running().split("\n").find(line => line.includes("/packages/core/dist/server.js")).trim().split(" ")[0]
  const given = readFileSync(`/proc/${hub}/environ`, "utf8").split("\0").filter(Boolean).map(pair => [pair.slice(0, pair.indexOf("=")), pair.slice(pair.indexOf("=") + 1)])
  const inherited = { ...Object.fromEntries(given.filter(([name]) => !/^(AGENTHUB|ELECTRON)_/.test(name))), AGENTHUB_MEMORY_WORKER: "0", AGENTHUB_NO_AUTO_UPDATE: "1" }
  say(["PATH", "APPDIR", "APPIMAGE", "LD_LIBRARY_PATH", "XDG_DATA_DIRS", "GSETTINGS_SCHEMA_DIR"].map(name => `${name}=${inherited[name]}`).join(" "))
  process.kill(first.pid, "SIGTERM")
  for (let turn = 0; turn < 90 && alive(first.pid); turn += 1) await wait(500)
  must(!alive(first.pid), "the old version ends")
  spawn(old, ["--hidden"], { env: inherited, stdio: heard(), detached: true })
  await wait(3000)
  await ready("the old version again")
  await ends("the old version, all at once", () => true)
  copyFileSync(installer, `${old}.incoming`)
  chmodSync(`${old}.incoming`, 0o755)
  renameSync(`${old}.incoming`, old)
  writeFileSync(output, "")
  spawn(old, ["--hidden", "--updated"], { env: inherited, stdio: heard(), detached: true })
    .on("exit", (code, signal) => say(`the new version ended with ${code ?? signal}`))
} else {
  spawn(installer, ["--updated", "/S", "--force-run"], { env, stdio: "ignore", detached: true })
  for (let turn = 0; turn < 240 && alive(first.pid); turn += 1) await wait(500)
  must(!alive(first.pid), "the old version ends")
}
await wait(5000)
await ready("the new version")
const now = running()
say(now)
must(/agenthub-core/.test(now), "the hub is the new one")
/** What changes by itself is left out, and each list is told by its elements. */
const plain = value => JSON.parse(JSON.stringify(value, (key, held) => (["last_seen_at", "generated_at", "last_snapshot_hash", "last_hash"].includes(key) ? undefined : held)))
let after = await kept()
for (let turn = 0; turn < 30 && JSON.stringify(plain(after)) !== JSON.stringify(plain(before)) && JSON.stringify(after).includes("pending_sync"); turn += 1) { await wait(1000); after = await kept() }
for (const what of ["/api/catalog/servers", "/api/catalog/skills"]) {
  const [was, is] = [before[what][1], after[what][1]].map(list => new Map(plain(list).map(item => [item.slug, item])))
  for (const slug of new Set([...was.keys(), ...is.keys()])) {
    if (!was.has(slug) || !is.has(slug)) say(`${what} ${slug}: ${was.has(slug) ? "gone" : "new"}`)
    else for (const key of Object.keys(was.get(slug))) if (JSON.stringify(was.get(slug)[key]) !== JSON.stringify(is.get(slug)[key])) say(`${what} ${slug}.${key}: ${JSON.stringify(was.get(slug)[key]).slice(0, 160)} -> ${JSON.stringify(is.get(slug)[key]).slice(0, 160)}`)
  }
}
for (const [what, was] of Object.entries(before)) {
  const [one, other] = [JSON.stringify(plain(was)), JSON.stringify(plain(after[what]))]
  must(one === other, `${what} is the same (${was[0]}, ${one.length})`)
  if (one !== other) { let at = 0; while (one[at] === other[at]) at += 1; console.log(`  before ${one.slice(Math.max(0, at - 120), at + 300)}\n  after  ${other.slice(Math.max(0, at - 120), at + 300)}`) }
}
for (const [name, text] of Object.entries(contents())) { must(text === files[name], `the configuration of ${name} is the same`); if (text !== files[name]) console.log(text) }
say(`the bridge that was open sees ${await open.tools()} tools`)
const older = new Bridge("a client that was open", files.claude)
must(await older.tools() > 100, "what the old version wrote still opens the hub")
const again = new Bridge("a new bridge")
const seen = await again.tools()
must(seen > 100, `a client sees ${seen} tools`)
must((await call("write_note", { text: "Después de actualizar", project_id: project.id }))[0] === 200, "a note is written")
if (!image) { say(readdirSync(dirname(next)).join(" ")); must(!existsSync(join(dirname(next), "resources", "app", "packages")), "the old version left no files") }
for (const bridge of [open, older, again]) bridge.program.kill()
if (windows) run("taskkill", ["/IM", basename(next), "/F", "/T"])
else {
  await ends("the new version", line => /agent-hub --hidden/.test(line))
  spawn(old, ["--hidden"], { env, stdio: heard(), detached: true })
  await wait(3000)
  await ready("the new version again")
  await ends("the new version, all at once", () => true)
}
await wait(5000)
say("left running:", running() || "nothing")
told()
if (wrong.length) { console.log(`\nWRONG:\n${wrong.join("\n")}`); process.exit(1) }
process.exit(0)
