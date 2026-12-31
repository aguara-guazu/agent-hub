// Stands in for the programs of the person: claude, codex, kiro-cli and opencode. It does what
// script.json of STAND_IN says and leaves what it was given in record.jsonl.
import { appendFileSync, existsSync, readFileSync } from "node:fs"
import { createServer } from "node:http"
import { basename, dirname, join } from "node:path"
import { createInterface } from "node:readline"

const [program, ...args] = process.argv.slice(2)
const folder = process.env.STAND_IN
const script = JSON.parse(readFileSync(join(folder, "script.json"), "utf8"))[program]
const record = (value) => appendFileSync(join(folder, "record.jsonl"), JSON.stringify({ program, ...value }) + "\n")
const text = (value) => (typeof value === "string" ? value : JSON.stringify(value) + "\n")
const say = (values) => { for (const value of values ?? []) process.stdout.write(text(value)) }

const NAMES = ["NO_COLOR", "ENABLE_CLAUDEAI_MCP_SERVERS", "KIRO_API_KEY", "CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT", "CODEX_THREAD_ID",
  "CODEX_INTERNAL_ORIGINATOR_OVERRIDE", "CLAUDE_CODE_EFFORT_LEVEL", "ELECTRON_RUN_AS_NODE", "AGENTHUB_JWT_SECRET", "OPENCODE_SERVER_USERNAME",
  "OPENCODE_DISABLE_PROJECT_CONFIG", "OPENCODE_DISABLE_CLAUDE_CODE", "OPENCODE_CONFIG_CONTENT", "OPENCODE_CONFIG", "OPENCODE_CONFIG_DIR"]
const env = Object.fromEntries(NAMES.filter((name) => name in process.env).map((name) => [name, process.env[name]]))
const cwd = [basename(dirname(process.cwd())), basename(process.cwd()).slice(0, 4)]
const profile = ".kiro/agents/agenthub-memory.json"
record({ args, env, cwd, ...(existsSync(profile) ? { profile: JSON.parse(readFileSync(profile, "utf8")) } : {}) })
appendFileSync(join(folder, "pids"), `${process.pid} ${Date.now()}\n`)

if (program === "opencode") serve()
else {
  const play = (script ?? []).find(({ when }) => args.join(" ").includes(when)) ?? { err: "no part for it", exit: 9 }
  if (play.talk) {
    createInterface({ input: process.stdin }).on("line", (line) => {
      record({ line: JSON.parse(line) })
      say(play.talk.find(([part]) => line.includes(part))?.[1])
      if (play.leaves && line.includes(play.leaves)) process.exit(play.exit ?? 0)
    })
  } else {
    let input = ""
    process.stdin.setEncoding("utf8").on("data", (piece) => { input += piece }).on("end", () => {
      record({ input })
      if (play.hang) return void setInterval(() => {}, 1000)
      process.stderr.write(play.err ?? "")
      say(play.out)
      for (let left = play.many ?? 0; left > 0; left--) process.stdout.write("x".repeat(1_000_000))
      process.exitCode = play.exit ?? 0
    })
  }
}

function serve() {
  let sessions = 0
  let asked = []
  let waiting
  let arrive
  const arrived = new Promise((resolve) => { arrive = resolve })
  const turns = [...(script.turns ?? [])]
  const password = process.env.OPENCODE_SERVER_PASSWORD
  const known = `Basic ${Buffer.from(`agenthub:${password}`).toString("base64")}`
  const server = createServer(async (request, response) => {
    let raw = ""
    for await (const piece of request) raw += piece
    const { method, url } = request
    const directory = request.headers["x-opencode-directory"]
    const body = raw ? JSON.parse(raw) : undefined
    // How many times it asks depends on how long the answer takes.
    if (url !== "/permission") {
      record({ method, url, body, known: request.headers.authorization === known, here: directory === undefined ? null : basename(directory) === basename(process.cwd()) })
    }
    const answer = ({ status = 200, body = {}, raw }) => {
      response.writeHead(status, { "content-type": "application/json" }).end(status === 204 ? undefined : raw ?? JSON.stringify(body))
    }
    if (url === "/provider") return answer(script.provider)
    if (url === "/permission") {
      // Both are asked at once, and a wrong answer here ends the other one before it is written down.
      if (script.permission) await arrived
      return answer(script.permission ?? { body: asked })
    }
    if (url.startsWith("/permission/")) {
      asked = asked.filter(({ id }) => !url.includes(encodeURIComponent(id)))
      answer({ body: true })
      if (!asked.some(({ sessionID }) => sessionID === `ses_${sessions}`)) waiting?.()
      return
    }
    if (method === "DELETE") return answer(script.deleted ?? { body: true })
    if (url === "/session") return answer(script.session ?? { body: { id: `ses_${++sessions}` } })
    arrive()
    const turn = turns.length > 1 ? turns.shift() : turns[0]
    if (turn.hang) return
    if (turn.crash) process.exit(1)
    if (turn.asks) {
      asked = turn.asks.map((one) => ({ ...one, sessionID: one.sessionID ?? `ses_${sessions}` }))
      await new Promise((resolve) => { waiting = resolve })
      asked = []
    }
    answer(turn)
  })
  if (script.leaves) process.exit(1)
  server.listen(0, "127.0.0.1", () => {
    if (!script.silent) console.log(`noise\nopencode server listening on http://127.0.0.1:${server.address().port}`)
  })
}
