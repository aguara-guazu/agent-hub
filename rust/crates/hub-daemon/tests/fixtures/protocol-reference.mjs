// The protocol of 1.0.3 driving the synthetic client through the scenarios given on stdin.
import { readFileSync, existsSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const dist = (file) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/daemon/dist/${file}`).href)
const { ChatProtocol } = await dist("chat-protocol.js")
const scenarios = JSON.parse(readFileSync(0, "utf8"))
const results = []

for (const [index, scenario] of scenarios.entries()) {
  const log = join(process.env.STATE, `${index}.jsonl`)
  const seen = []
  const env = { ...process.env, ...scenario.env, CLI_FORMAT: scenario.format, CLI_LOG: log }
  const protocol = new ChatProtocol(scenario.format, process.execPath, [join(process.env.FIXTURES, "chat-cli.cjs")], process.env.STATE,
    (text) => seen.push({ output: text }),
    async (params) => {
      seen.push({ permission: params })
      return scenario.choice ? { outcome: { outcome: "selected", optionId: scenario.choice } } : { outcome: { outcome: "cancelled" } }
    }, env)
  protocol.onQuotaChanged = (method) => seen.push({ quota: method })
  protocol.onSessionInfo = (update) => seen.push({ info: update })
  const attempt = async (work) => {
    try { seen.push({ ok: (await work()) ?? null }) } catch (error) { seen.push({ error: error.message }) }
  }
  await attempt(() => protocol.start("/synthetic/repo", scenario.servers, scenario.resume))
  if (scenario.meta) protocol.promptMeta = scenario.meta
  for (const step of scenario.steps) {
    if (step.startsWith("cancel:")) {
      const turn = attempt(() => protocol.prompt(step.slice(7)))
      await new Promise((done) => setTimeout(done, 400))
      protocol.cancel()
      await turn
    } else await attempt(() => protocol.prompt(step))
  }
  await protocol.close()
  await attempt(() => protocol.prompt("after close"))
  const received = existsSync(log) ? readFileSync(log, "utf8").trim().split("\n").map((line) => JSON.parse(line)) : []
  results.push({ seen, received })
}
process.stdout.write(JSON.stringify(results), () => process.exit(0))
