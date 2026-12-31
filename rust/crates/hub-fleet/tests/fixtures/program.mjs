// What a test wants of Claude Code, Codex or Kiro: it follows the steps of FAKE_STEPS, in the turn
// of its launch, and notes in FAKE_LOG how it was started and what it is told.
import { spawn } from "node:child_process"
import { appendFileSync, existsSync, readFileSync } from "node:fs"
import { createInterface } from "node:readline"

const [program, ...args] = process.argv.slice(2)
const note = value => appendFileSync(process.env.FAKE_LOG, JSON.stringify(value) + "\n")
if (args[0] === "--version") {
  console.log(`${program} 1.22.333-beta.4 (test)`)
  process.exit(0)
}
const before = existsSync(process.env.FAKE_LOG) ? readFileSync(process.env.FAKE_LOG, "utf8").split("\n").filter(line => line.includes('"started"')).length : 0
const own = name => Object.keys(process.env).filter(key => key.startsWith(name)).sort()
note({ started: program, pid: process.pid, args, folder: process.cwd(), hub: own("AGENTHUB_"), orca: own("ORCA_"), claude: own("CLAUDE") })
const steps = JSON.parse(readFileSync(process.env.FAKE_STEPS, "utf8"))[before] ?? []
const after = name => args[args.indexOf(name) + 1]
const known = { session: args.includes("--resume") ? after("--resume") : after("--session-id"), pid: process.pid }

// What it was told just before is noted too, and then it ends as if it did not listen.
const leaves = () => setTimeout(() => { process.off("SIGTERM", leaves); process.kill(process.pid, "SIGTERM") }, 60)
process.on("SIGTERM", leaves)

setInterval(() => {}, 60_000)

// The code of a login is not JSON.
const read = line => { try { return JSON.parse(line) } catch { return { text: line } } }
const heard = []
let wake
createInterface({ input: process.stdin }).on("line", line => {
  const packet = read(line)
  note({ heard: packet })
  heard.push(packet)
  wake?.()
}).on("close", () => note({ closed: true }))
const fits = (packet, wanted) => Object.entries(wanted).every(([key, value]) => value !== null && typeof value === "object"
  ? packet?.[key] && fits(packet[key], value) : packet?.[key] === value)
// "$name" is what was kept with that name; "$last.path" something of the last packet that it waited for.
const fill = value => {
  if (typeof value === "string" && value.startsWith("$")) return value.slice(1).split(".").reduce((from, key) => from?.[key], known)
  if (Array.isArray(value)) return value.map(fill)
  return value && typeof value === "object" ? Object.fromEntries(Object.entries(value).map(([key, item]) => [key, fill(item)])) : value
}
for (const [name, value, keep] of steps) {
  if (name === "wait") {
    let at
    while ((at = heard.findIndex(packet => fits(packet, value))) < 0) await new Promise(resolve => { wake = resolve })
    known.last = heard.splice(at, 1)[0]
    if (keep) known[keep] = known.last
  }
  if (name === "say") process.stdout.write(JSON.stringify(fill(value)) + "\n")
  if (name === "raw") process.stdout.write(value)
  if (name === "long") process.stdout.write("x".repeat(value) + "\n")
  if (name === "warn") process.stderr.write(value)
  if (name === "sleep") await new Promise(resolve => setTimeout(resolve, value))
  if (name === "stubborn") process.off("SIGTERM", leaves).on("SIGTERM", () => note({ asked: "SIGTERM" }))
  if (name === "child") note({ child: spawn(process.execPath, ["-e", "process.on('SIGTERM', () => {}); setTimeout(() => {}, 60000)"], { stdio: "ignore" }).pid })
  if (name === "signal") process.kill(process.pid, value)
  if (name === "exit") process.exit(value)
}
note({ done: true })
