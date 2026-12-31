// The workers of 1.0.3 with the same orders.
import { readFileSync, statSync, writeFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const [folder, repository] = process.argv.slice(2)
const { FleetProcessManager } = await import(pathToFileURL(join(repository, "packages/memory/dist/agents/fleet-process.js")).href)
const { orders, timing } = JSON.parse(readFileSync(join(folder, "orders.json"), "utf8"))
const events = [], told = []
const fleet = new FleetProcessManager(join(folder, "logs"), {
  ...(timing.request ? { requestTimeoutMs: timing.request } : {}), ...(timing.shutdown ? { shutdownTimeoutMs: timing.shutdown } : {}),
  onEvent: event => { events.push(event) },
  onKiroSessionInfo: info => { told.push(info) },
})
const until = async (id, state, gone) => {
  const limit = Date.now() + 20_000
  while (fleet.status(id)?.state !== state || gone && !fleet.status(id).cleanup_state) {
    if (Date.now() > limit) throw new Error(`${id} is not ${state}: ${JSON.stringify(fleet.status(id))}`)
    await new Promise(resolve => setTimeout(resolve, 5))
  }
}
// Windows ends a program without letting it note what it was just told.
const settled = async () => {
  const noted = () => statSync(process.env.FAKE_LOG, { throwIfNoEntry: false })?.size ?? 0
  let known = noted(), since = Date.now()
  while (process.platform === "win32" && Date.now() - since < 500) {
    await new Promise(resolve => setTimeout(resolve, 20))
    if (noted() !== known) [known, since] = [noted(), Date.now()]
  }
}
const run = {
  start: input => fleet.start({ ...input, env: process.env }),
  send: (id, text) => fleet.send(id, text),
  enqueue: (id, text) => fleet.enqueue(id, text),
  answer: (id, at, answers) => fleet.answer(id, fleet.status(id)?.questions?.[at]?.id ?? "none", answers),
  interrupt: id => fleet.interrupt(id),
  stop: id => fleet.stop(id),
  stop_again: id => fleet.retryStop(id),
  until: async (id, state) => { await until(id, state); return null },
  done: async id => {
    while (!fleet.status(id)?.cleanup_state && !readFileSync(process.env.FAKE_LOG, "utf8").includes('"done"')) await new Promise(resolve => setTimeout(resolve, 5))
    await new Promise(resolve => setTimeout(resolve, process.platform === "win32" ? 1000 : 150))
    if (fleet.status(id).state === "failed") await until(id, "failed", true)
    return null
  },
  failed: async id => { await until(id, "failed", true); return null },
  sleep: async time => { await new Promise(resolve => setTimeout(resolve, time)); return null },
  status: id => fleet.status(id) ?? null,
  activity: (id, after) => fleet.activity(id, after),
  worked: id => { const at = fleet.activityAt(id); return at ? [at.at, at.turn_id] : null },
  live: () => [...fleet.liveIds()].sort(),
  gone: id => fleet.exitConfirmed(id),
  mid_turn: id => fleet.supportsMidTurn(id),
  close: () => fleet.close(),
}
const acts = ["start", "send", "enqueue", "answer", "interrupt", "stop", "stop_again"]
const answers = []
for (const [name, ...args] of orders) {
  if (name === "stop" || name === "close") await settled()
  try { const answer = await run[name](...args); answers.push(acts.includes(name) ? answer.id : answer ?? null) } catch (error) { answers.push({ refused: error.message }) }
}
await settled()
await fleet.close()
writeFileSync(join(folder, "theirs.json"), JSON.stringify({ answers, events, told }))
process.exit(0)
