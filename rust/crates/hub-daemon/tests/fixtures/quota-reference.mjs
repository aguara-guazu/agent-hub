// The quota modules of the daemon of 1.0.x. With `pure` it evaluates the cases read from stdin;
// with `serve` it is the synthetic hub and provider both daemons talk to; with `drive` it runs the
// 1.0.x probes against it.
import { rmSync } from "node:fs"
import { createServer } from "node:http"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const dist = (file) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/daemon/dist/${file}`).href)
const read = async (stream) => { let text = ""; for await (const chunk of stream) text += chunk; return text }

async function pure() {
  const a = await dist("usage-quota-adapters.js")
  const c = await dist("usage-quota-collector.js")
  const h = await dist("usage-quota-hook.js")
  const calls = {
    codex: ([raw, account, now]) => a.codexQuotas(raw, account ?? undefined, now),
    claude: ([raw, now]) => a.claudeQuotas(raw, now),
    control: ([raw, now]) => a.claudeControlQuotas(raw, now),
    kiro: ([raw, now]) => a.kiroQuotas(raw, now),
    rate: ([now]) => a.kiroRateLimit(now),
    google: ([raw, cli, now]) => a.googleQuotas(raw, cli, now),
    antigravity: ([raw, now]) => a.antigravityQuotas(raw, now),
    opencode: ([raw, now]) => a.opencodeQuotas(raw, now),
    account: ([raw]) => a.codexAccountId(raw) ?? null,
    opaque: ([provider, id]) => a.opaqueQuotaAccount(provider, id),
    compatible: ([cli, args]) => c.quotaProbeCompatibleArgs(cli, args),
    safe: ([command]) => h.quotaHookProfileSafe(command),
    profile: ([cli, command, env, cwd]) => [c.quotaProfileRef(cli, command, env, cwd ?? undefined), c.quotaProfileKey(cli, command, env, cwd ?? undefined)],
  }
  const cases = JSON.parse(await read(process.stdin))
  process.stdout.write(JSON.stringify(cases.map(([name, args]) => calls[name](args))))
}

async function serve() {
  let log = []
  const server = createServer(async (request, response) => {
    const body = await read(request)
    const send = (value) => response.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify(value))
    if (request.url === "/__log") { const taken = log; log = []; return send(taken) }
    const json = request.headers["content-type"]?.startsWith("application/json")
    log.push({ method: request.method, url: request.url, authorization: request.headers.authorization ?? "", body: json && body ? JSON.parse(body) : body })
    const binding = { binding_id: "b", binding_version: 1, cli: "c", provider: "p" }
    if (request.url === "/api/memory/usage/installed" || request.url === "/api/memory/usage/native") return send({ binding })
    if (request.url === "/token") return send({ access_token: "refreshed" })
    if (request.url === "/v1internal:loadCodeAssist") return send({ cloudaicompanionProject: "synthetic-project" })
    if (request.url === "/v1internal:retrieveUserQuota") return send({ buckets: [{ modelId: "gemini-x", remainingFraction: 0.25, resetTime: "2099-01-01T00:00:00Z" }] })
    if (request.url === "/zen/go/v1/usage") return send({ usage: { rolling: { percent: 10, resetsAt: "2099-01-01T00:00:00Z" } } })
    response.writeHead(404).end()
  })
  await new Promise((done) => server.listen(0, "127.0.0.1", done))
  process.stdout.write(`http://127.0.0.1:${server.address().port}\n`)
  process.stdin.resume()
  process.stdin.on("end", () => process.exit(0))
}

async function drive([mode, origin, stateDir, agentId, extra]) {
  const { DaemonState } = await dist("state.js")
  const state = new DaemonState(stateDir)
  if (mode === "installed") {
    const { collectInstalledQuota } = await dist("usage-quota-installed.js")
    await collectInstalledQuota(state, agentId, process.env.HOME)
  } else if (mode === "statusline") {
    const { reportClaudeStatusline } = await dist("usage-quota-statusline.js")
    const lines = []
    for (const input of JSON.parse(extra)) {
      // Without its lease each sample reaches the replay check.
      rmSync(join(stateDir, "usage-probes"), { recursive: true, force: true })
      lines.push(await reportClaudeStatusline(stateDir, agentId, input))
    }
    process.stdout.write(JSON.stringify(lines))
  } else if (mode === "hook") {
    const { runQuotaHookProbe } = await dist("usage-quota-hook.js")
    const { inspectNativeProcess } = await import(pathToFileURL(`${process.env.REPOSITORY}/packages/gateway/dist/native-process.js`).href)
    const input = JSON.parse(extra), began = Date.now()
    const known = await inspectNativeProcess(input.process_id)
    process.stdout.write(JSON.stringify({ known: known ?? null, took: Date.now() - began }))
    await runQuotaHookProbe(stateDir, agentId, input)
  } else if (mode === "http") {
    const { readHttpQuota } = await dist("usage-quota-http.js")
    const fetcher = (url, init) => fetch(origin + new URL(url).pathname, init)
    process.stdout.write(JSON.stringify(await readHttpQuota(extra, process.env.HOME, AbortSignal.timeout(10000), process.env, fetcher)))
  }
}

const [mode, ...args] = process.argv.slice(2)
await (mode === "pure" ? pure() : mode === "serve" ? serve() : drive(args))
