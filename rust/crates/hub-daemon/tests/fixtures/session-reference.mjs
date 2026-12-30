// The connected terminal and the OpenCode bridge of 1.0.3 against a synthetic local broker.
// `serve` is only the broker; `terminal` and `bridge` run the reference on this process's pipes, and
// `tui` on this process's terminal.
import { createServer } from "node:http"
import { appendFileSync } from "node:fs"
import { pathToFileURL } from "node:url"

const dist = (file) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/daemon/dist/${file}`).href)
const [mode, ...rest] = process.argv.slice(2)

if (mode === "serve") {
  const session = { id: "s1", label: "Synthetic" }
  let log = []
  let script = {}
  const server = createServer(async (request, response) => {
    let text = ""
    for await (const chunk of request) text += chunk
    if (request.url === "/__log") {
      response.end(JSON.stringify(log))
      log = []
      return
    }
    if (request.url === "/__script") {
      script = JSON.parse(text)
      log = []
      return response.end("{}")
    }
    const body = JSON.parse(text)
    log.push({ url: request.url, body })
    const reply = (status, answer) => response.writeHead(status, { "content-type": "application/json" }).end(JSON.stringify(answer))
    if (request.url.endsWith("/usage/native")) return reply(200, body.action === "bind" ? { binding: { id: "binding" } } : {})
    // One scripted answer per event, in order; a `Watch` without one stays open.
    const queued = script[body.event]?.shift()
    if (queued) return reply(queued.status ?? 200, queued.body ?? {})
    if (body.event !== "Watch") reply(200, { session, pending: [] })
  })
  await new Promise((done) => server.listen(0, "127.0.0.1", done))
  process.stdout.write(`http://127.0.0.1:${server.address().port}\n`)
  process.stdin.on("end", () => process.exit(0)).resume()
} else if (mode === "terminal") {
  const { runChatTerminal } = await dist("chat-terminal.js")
  // Permissions are only asked of a person at a terminal; line editing stays off.
  const write = process.stdout.write.bind(process.stdout)
  process.stdout.write = (text, ...more) => {
    if (String(text).includes("Escucha activa")) process.stdin.isTTY = true
    return write(text, ...more)
  }
  const code = await runChatTerminal(process.env.STATE, "agent-1", [], rest[0] || undefined, async (events) => {
    appendFileSync(process.env.INGEST, `${JSON.stringify(events)}\n`)
  }).catch((error) => {
    process.stderr.write(`${error.message}\n`)
    return 1
  })
  process.stdout.write("", () => process.exit(code))
} else if (mode === "tui") {
  const { runChatTui } = await dist("chat-tui.js")
  const code = await runChatTui(process.env.STATE, "agent-1", []).catch((error) => {
    process.stderr.write(`${error.message}\n`)
    return 1
  })
  process.stdout.write("", () => process.exit(code))
} else {
  const { runChatBridge } = await dist("chat-bridge.js")
  const code = await runChatBridge(process.env.STATE, "agent-1").catch((error) => {
    process.stderr.write(`${error.message}\n`)
    return 1
  })
  process.stdout.write("", () => process.exit(code))
}
