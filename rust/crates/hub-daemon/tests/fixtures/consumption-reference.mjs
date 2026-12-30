// The consumption readers of the daemon of 1.0.x. With `serve` it is the synthetic hub that keeps
// the cursors of both daemons; with `collect` it runs one cycle of 1.0.x; with `kiro` it feeds the
// updates read from stdin to the observer of 1.0.x.
import { createServer } from "node:http"
import { pathToFileURL } from "node:url"

const dist = (file) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/daemon/dist/${file}`).href)
const read = async (stream) => { let text = ""; for await (const chunk of stream) text += chunk; return text }

async function serve() {
  let links = [], log = []
  const server = createServer(async (request, response) => {
    const body = await read(request)
    const send = (value) => response.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify(value))
    if (request.url === "/__links") { links = JSON.parse(body); log = []; return send({}) }
    if (request.url === "/__log") { const taken = log; log = []; return send(taken) }
    const url = new URL(request.url, "http://hub")
    if (url.pathname.endsWith("/links")) {
      const agent = url.searchParams.get("agent_id")
      log.push({ url: request.url, authorization: request.headers.authorization })
      return send({ items: links.filter((link) => `agent-${link.cli_kind}` === agent) })
    }
    const parsed = JSON.parse(body)
    log.push({ url: request.url, authorization: request.headers.authorization, body: parsed })
    const link = links.find((item) => item.hub_session_id === parsed.cursor?.hub_session_id)
    if (link) Object.assign(link, parsed.cursor)
    send({})
  })
  await new Promise((done) => server.listen(0, "127.0.0.1", done))
  process.stdout.write(`http://127.0.0.1:${server.address().port}\n`)
  process.stdin.resume()
  process.stdin.on("end", () => process.exit(0))
}

const [mode, stateDir] = process.argv.slice(2)
if (mode === "serve") await serve()
else if (mode === "collect") {
  const { DaemonState } = await dist("state.js")
  const { startConsumptionCollectors } = await dist("usage-consumption/collector.js")
  // The first cycle keeps the process alive until it ends.
  startConsumptionCollectors(new DaemonState(stateDir), process.env.HOME).close()
} else {
  const { createKiroConsumptionObserver } = await dist("usage-consumption/kiro.js")
  const events = [], warnings = []
  const observe = createKiroConsumptionObserver({
    hub_session_id: "h", native_session_id: "n", model: "m",
    ingest: async (batch) => { events.push(...batch) }, warn: (reason) => warnings.push(reason),
  })
  for (const update of JSON.parse(await read(process.stdin))) observe(update)
  process.stdout.write(JSON.stringify({ events, warnings }))
}
