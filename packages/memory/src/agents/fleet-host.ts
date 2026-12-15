import { spawn, execFileSync } from "node:child_process"

// Only the detached session leader can drain its own group. No persisted numeric PID is used.
if (!process.send || process.platform === "win32" || process.env.AGENTHUB_FLEET_HOST !== "1") process.exit(1)
const [command, ...args] = process.argv.slice(2)
if (!command || !["codex", "claude", "kiro-cli"].includes(command)) process.exit(1)
const group = Number(execFileSync("/bin/ps", ["-o", "pgid=", "-p", String(process.pid)], { encoding: "utf8", timeout: 2000 }).trim())
if (group !== process.pid) process.exit(1)
const env = { ...process.env }
delete env.ELECTRON_RUN_AS_NODE
delete env.AGENTHUB_FLEET_HOST
let stopping = false
function shutdown(force = false) {
  if (force) process.kill(0, "SIGKILL")
  if (stopping) return
  stopping = true
  process.kill(0, "SIGTERM")
  setTimeout(() => shutdown(true), 400)
}
process.on("message", signal => {
  if (signal === "SIGTERM" || signal === "SIGKILL") shutdown(signal === "SIGKILL")
})
process.on("disconnect", () => shutdown())
process.on("SIGTERM", () => shutdown())
process.on("SIGINT", () => shutdown())
const child = spawn(command, args, { env, stdio: "inherit" })
function finish(code: number | null, signal: NodeJS.Signals | null) {
  if (process.connected) process.send?.({ type: "fleet_exit", code, signal }, () => undefined)
  shutdown()
}
child.once("error", () => finish(127, null))
child.once("exit", finish)
