/* global AbortSignal, Buffer, clearTimeout, fetch, setTimeout */
import { spawn } from "node:child_process"
import { realpathSync } from "node:fs"
import { chmod, cp, mkdir, readFile, realpath, symlink, writeFile } from "node:fs/promises"
import { createServer } from "node:net"
import { userInfo } from "node:os"
import { dirname, join, resolve } from "node:path"
import { setTimeout as sleep } from "node:timers/promises"
import { fileURLToPath } from "node:url"
import { digest, firstEvent, zipEntries } from "./payload.mjs"

export const HERE = dirname(fileURLToPath(import.meta.url))
/** The last version in TypeScript, built: the one of `npm run reference` unless another copy is named. */
export const ROOT = resolve(process.env.AGENTHUB_REFERENCE ?? join(HERE, "../../.reference"))

// Fixed credentials of the synthetic hubs: both sides must accept the same requests.
export const SYNTHETIC = {
  jwt: "parity-jwt-0000000000000000000000000000000000000000",
  bootstrap: "parity-bootstrap-000000000000000000000000000000",
  drain: "parity-drain-0000000000000000000000000000000000",
}
const REQUEST_TIMEOUT_MS = 30_000

/**
 * Stand-in for `security`: synthetic keys kept in files under the sandbox HOME, with the exit codes
 * the Hub reads (44 for a missing item). The real tool is never on PATH and securityd is denied.
 */
const FAKE_KEYCHAIN = `#!/bin/sh
store="$HOME/.parity-keychain"
mkdir -p "$store"
item() {
  service=""; account=""; value=""; update=""
  while [ $# -gt 0 ]; do
    case "$1" in
      -s) service="$2"; shift 2 ;;
      -a) account="$2"; shift 2 ;;
      -U) update=1; shift ;;
      -w) if [ $# -gt 1 ]; then value="$2"; shift 2; else shift; fi ;;
      *) shift ;;
    esac
  done
}
case "$1" in
  find-generic-password)
    shift; item "$@"
    [ -f "$store/$service.$account" ] && { cat "$store/$service.$account"; exit 0; }
    echo "security: The specified item could not be found in the keychain." >&2
    exit 44 ;;
  -i)
    while read -r command rest; do
      [ "$command" = add-generic-password ] || exit 1
      item $rest
      [ -z "$update" ] && [ -f "$store/$service.$account" ] && exit 45
      printf '%s\\n' "$value" > "$store/$service.$account"
    done
    exit 0 ;;
esac
exit 1
`

export const DEFAULT_COMMANDS = {
  hub: "node packages/core/dist/server.js",
  daemon: "node packages/daemon/dist/cli.js",
  gateway: "node packages/gateway/dist/gateway-cli.js",
}

export async function freePort() {
  const server = createServer()
  await new Promise(done => server.listen(0, "127.0.0.1", done))
  const { port } = server.address()
  await new Promise(done => server.close(done))
  return port
}

function sandboxArguments(port) {
  if (process.platform !== "darwin") throw new Error("the isolation profile of this suite only supports macOS")
  const home = userInfo().homedir
  const parameters = {
    REAL_APP_STATE: join(home, "Library/Application Support/Agent Hub"),
    REAL_DOT_STATE: join(home, ".agenthub"),
    REAL_KEYCHAINS: join(home, "Library/Keychains"),
    REAL_CLAUDE: join(home, ".claude"),
    REAL_CODEX: join(home, ".codex"),
    REAL_KIRO: join(home, ".kiro"),
    REPO: ROOT,
    PARITY: HERE,
    NODE: realpathSync(process.execPath),
    HUB_PORT: String(port),
  }
  return [...Object.entries(parameters).flatMap(([name, value]) => ["-D", `${name}=${value}`]), "-f", join(HERE, "sandbox.sb")]
}

export async function prepareSandbox(directory, seed) {
  await mkdir(directory, { recursive: true })
  const root = await realpath(directory)
  for (const name of ["home", "tmp", "bin", "state"]) await mkdir(join(root, name), { recursive: true })
  if (seed) await cp(seed, join(root, "state"), { recursive: true })
  await writeFile(join(root, "bin/security"), FAKE_KEYCHAIN)
  await chmod(join(root, "bin/security"), 0o755)
  await symlink(process.execPath, join(root, "bin/node")).catch(error => { if (error.code !== "EEXIST") throw error })
  return root
}

function environment(root, port, extra = {}) {
  return {
    HOME: join(root, "home"),
    TMPDIR: join(root, "tmp"),
    PATH: `${join(root, "bin")}:/usr/bin:/bin`,
    LANG: "en_US.UTF-8",
    TZ: "UTC",
    AGENTHUB_HUB_HOST: "127.0.0.1",
    AGENTHUB_HUB_PORT: String(port),
    AGENTHUB_LOCAL_MODE: "1",
    AGENTHUB_STARTER_CATALOG: "0",
    AGENTHUB_PROBE_RETRY_SECONDS: "0",
    AGENTHUB_SYNC_LONG_POLL_SECONDS: "1",
    AGENTHUB_MEMORY_WORKER: "0",
    AGENTHUB_DATABASE_PATH: join(root, "state/hub.db"),
    AGENTHUB_MEMORY_DIR: join(root, "state/memory"),
    AGENTHUB_JWT_SECRET: SYNTHETIC.jwt,
    AGENTHUB_DESKTOP_BOOTSTRAP_TOKEN: SYNTHETIC.bootstrap,
    AGENTHUB_UPDATE_DRAIN_SECRET: SYNTHETIC.drain,
    ...extra,
  }
}

function launch(root, port, command, args = [], { env = {}, cwd = ROOT } = {}) {
  const line = [command, ...args.map(argument => `'${String(argument).replaceAll("'", "'\\''")}'`)].join(" ").replaceAll("{port}", String(port))
  return spawn("/usr/bin/sandbox-exec", [...sandboxArguments(port), "/bin/sh", "-c", `exec ${line}`], {
    cwd, env: environment(root, port, env), stdio: ["pipe", "pipe", "pipe"], detached: true,
  })
}

function exited(child) {
  return child.exitCode !== null || child.signalCode !== null ? Promise.resolve() : new Promise(done => child.once("exit", done))
}

async function terminate(child) {
  if (child.exitCode !== null || child.signalCode !== null) return
  try { process.kill(-child.pid, "SIGTERM") } catch { /* already gone */ }
  await Promise.race([exited(child), sleep(5_000)])
  if (child.exitCode === null && child.signalCode === null) {
    try { process.kill(-child.pid, "SIGKILL") } catch { /* already gone */ }
    await exited(child)
  }
}

/** `node <script>` or a binary, with paths relative to the repository. */
export function launcherOf(command) {
  const words = [...command.matchAll(/"([^"]*)"|'([^']*)'|(\S+)/g)].map(match => match[1] ?? match[2] ?? match[3])
  return words[0] === "node"
    ? { runtime: realpathSync(process.execPath), entry: resolve(ROOT, words[1]) }
    : { runtime: resolve(ROOT, words[0]) }
}

export class Hub {
  constructor({ label, root, port, commands, env = {} }) {
    Object.assign(this, { label, root, port, commands, extraEnv: env })
    this.base = `http://127.0.0.1:${port}`
    this.output = ""
  }

  /** What the hub writes into client configurations to start its gateway. */
  get launcher() {
    return launcherOf(this.commands.daemon)
  }

  async start() {
    this.child = launch(this.root, this.port, this.commands.hub, [], { env: this.extraEnv })
    for (const stream of [this.child.stdout, this.child.stderr]) stream.on("data", chunk => { this.output = (this.output + chunk).slice(-20_000) })
    for (let attempt = 0; attempt < 300; attempt += 1) {
      if (this.child.exitCode !== null) break
      try { if ((await fetch(`${this.base}/health`, { signal: AbortSignal.timeout(1_000) })).ok) return await this.signIn() } catch { /* starting */ }
      await sleep(100)
    }
    throw new Error(`${this.label} hub did not start: ${this.output.slice(-2_000)}`)
  }

  async stop() {
    if (this.child) await terminate(this.child)
  }

  async signIn() {
    const response = await this.request("POST", "/api/auth/desktop-session", { token: SYNTHETIC.bootstrap })
    if (response.status !== 200) throw new Error(`${this.label} desktop session: HTTP ${response.status}`)
    this.token = response.body.access_token
    this.mcpToken = (await readFile(join(this.root, "state/memory/secrets/memory-mcp"), "utf8")).trim()
  }

  credential(auth) {
    if (auth === "none") return null
    if (auth === "session" || auth === undefined) return `Bearer ${this.token}`
    if (auth === "mcp") return this.mcpToken
    if (auth === "drain") return null
    if (auth === "daemon") return `Bearer ${this.daemonToken}`
    return `Bearer ${auth}`
  }

  async request(method, path, { body, token, auth, headers = {}, timeout = REQUEST_TIMEOUT_MS } = {}) {
    const authorization = token ? `Bearer ${token}` : this.credential(auth)
    const sent = {
      ...(authorization ? { authorization } : {}),
      ...(auth === "drain" ? { "x-agenthub-update-secret": SYNTHETIC.drain } : {}),
      ...(body === undefined ? {} : { "content-type": "application/json" }),
      ...headers,
    }
    const response = await fetch(this.base + path, {
      method, headers: sent, redirect: "manual", signal: AbortSignal.timeout(timeout),
      ...(body === undefined ? {} : { body: typeof body === "string" || Buffer.isBuffer(body) ? body : JSON.stringify(body) }),
    }).catch(error => { throw new Error(`${this.label} hub: ${method} ${path} ${String(body?.params?.name ?? "")} did not answer (${error.cause?.code ?? error.name})`) })
    const received = Object.fromEntries(response.headers)
    const type = received["content-type"] ?? ""
    if (type.startsWith("text/event-stream")) return { status: response.status, headers: received, body: { "<event-stream>": await firstEvent(response.body) } }
    const bytes = Buffer.from(await response.arrayBuffer())
    let parsed = bytes.toString("utf8")
    if (type.includes("json") && parsed) {
      try { parsed = JSON.parse(parsed) } catch { /* compared as text */ }
    } else if (/zip/.test(type)) parsed = { zip: zipEntries(bytes) }
    else if (/octet-stream|audio|image|pdf/.test(type)) parsed = { sha256: digest(bytes), binary_bytes: bytes.length }
    const raw = /zip/.test(type) ? bytes : undefined
    return { status: response.status, headers: received, body: parsed, raw }
  }

  async run(kind, args, { input, cwd, env } = {}) {
    const child = launch(this.root, this.port, this.commands[kind], args, { cwd, env })
    let stdout = "", stderr = ""
    child.stdout.on("data", chunk => { stdout += chunk })
    child.stderr.on("data", chunk => { stderr += chunk })
    child.stdin.end(input ?? "")
    const timer = setTimeout(() => void terminate(child), REQUEST_TIMEOUT_MS)
    const [code] = await new Promise(done => child.once("close", (...result) => done(result)))
    clearTimeout(timer)
    return { exit: code, stdout, stderr }
  }

  /** Newline-delimited JSON-RPC session against a stdio MCP command. Notifications from the server are collected apart. */
  async stdio(kind, args, messages, { env } = {}) {
    const child = launch(this.root, this.port, this.commands[kind], args, { env })
    const replies = new Map()
    let pending = "", stderr = ""
    child.stderr.on("data", chunk => { stderr += chunk })
    child.stdout.on("data", chunk => {
      const lines = (pending + chunk).split("\n")
      pending = lines.pop()
      for (const line of lines.filter(Boolean)) {
        const message = JSON.parse(line)
        if (message.id !== undefined) replies.set(message.id, message)
      }
    })
    try {
      for (const message of messages) {
        child.stdin.write(`${JSON.stringify(message)}\n`)
        if (message.id === undefined) continue
        for (let attempt = 0; !replies.has(message.id); attempt += 1) {
          if (attempt > 300 || child.exitCode !== null) throw new Error(`${this.label} stdio: no reply to ${message.method}: ${stderr.slice(-800)}`)
          await sleep(50)
        }
      }
      return messages.filter(message => message.id !== undefined).map(message => replies.get(message.id))
    } finally {
      child.stdin.end()
      await Promise.race([exited(child), sleep(2_000)])
      await terminate(child)
    }
  }
}
