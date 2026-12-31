// The session of Claude Code of 1.0.3 with the same orders.
import { readFileSync, writeFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const [folder, repository] = process.argv.slice(2)
const { ClaudeSession } = await import(pathToFileURL(join(repository, "packages/memory/dist/agents/claude-session.js")).href)
const { orders, timing } = JSON.parse(readFileSync(join(folder, "orders.json"), "utf8"))
const told = []
let enabled = true
const session = new ClaudeSession({ env: process.env, cwd: join(folder, "work"), loginTimeoutMs: timing.login, statusTimeoutMs: timing.look })
session.notify = async notice => { told.push(notice) }
session.onChange = () => { told.push("changed") }
session.onRestored = async () => { told.push("restored") }
session.enabled = () => enabled
const nap = time => new Promise(resolve => setTimeout(resolve, time))
const run = {
  require: (member, team, name) => session.require({ member_id: member, team_id: team, name }),
  processing: () => session.requireProcessing(),
  assistant: () => session.requireAssistant(),
  works: source => session.confirm(source),
  refresh: () => session.refresh(),
  start: () => session.start(),
  cancel: () => session.cancel(),
  code: code => session.submitCode(code),
  suspend: () => session.suspend(),
  enabled: value => { enabled = value },
  sleep: nap,
  until: async state => { while (session.view().state !== state) await nap(5) },
  launched: async many => { while (readFileSync(process.env.FAKE_LOG, "utf8").split('"started"').length <= many) await nap(5) },
  view: () => session.view(),
}
const answers = []
setTimeout(() => { throw new Error(`an order never ends: ${orders[answers.length]}`) }, 60_000)
for (const [name, ...args] of orders) answers.push(await run[name](...args) ?? null)
session.suspend()
await nap(200)
writeFileSync(join(folder, "theirs.json"), JSON.stringify({ answers, told }))
process.exit(0)
