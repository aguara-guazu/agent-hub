// Runs the steps of argv[3] with the terminal sessions of the 1.0.3 assistants over the memory of argv[2]; prints what each turn gives to the terminal.
import { readFileSync } from "node:fs"
import { join } from "node:path"
import { setTimeout as sleep } from "node:timers/promises"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { AssistantSessions } = await load("assistants/sessions.js")
const { MemoryError } = await load("contracts.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()

let script = []
let calls = []
const terminal = async ({ provider, model, effort, cwd, prompt, sessionId, env, readTools }) => {
  const next = script.shift() ?? {}
  calls.push(["terminal", { provider, model, effort, cwd, prompt, session: sessionId ?? null, env: env ?? {}, readTools }])
  if (next.wait) await sleep(next.wait)
  calls.push(["answered", { prompt }])
  if (next.fail) throw new MemoryError(next.status ?? 502, next.fail, false, next.code)
  return { value: next.value ?? {}, ...(next.session === undefined ? {} : { sessionId: next.session }), inputTokens: 3, outputTokens: 4 }
}
const sessions = new AssistantSessions(db, terminal, {
  openTeams: async (project, cwd) => {
    calls.push(["open", { project, cwd }])
    if (project.startsWith("2")) return undefined
    return { env: { TEAM: "1" }, guidance: "Equipo disponible.", close: () => calls.push(["closed", { project }]) }
  },
  kiroKey: () => "synthetic-key",
  readTools: (provider) => [`${provider}_search`],
  claudeSession: (state) => calls.push(["claude", state]),
})

async function turn(asked) {
  const { project, repository, conversation, team, worktree, input } = asked
  const options = { ...(conversation ? { conversation } : {}), ...(team === false ? { team } : {}), ...(worktree ? { worktree } : {}) }
  try {
    const answer = await sessions.run(project, repository, options, { ...input, schema: {}, signal: new AbortController().signal })
    return { session: answer.sessionId ?? null, value: answer.value }
  } catch (error) {
    return { error: error.message }
  }
}

for (const step of JSON.parse(readFileSync(steps, "utf8"))) {
  if (step.sql) {
    await db.query(step.sql)
    continue
  }
  script = structuredClone(step.script ?? [])
  calls = []
  let answer
  if (step.dump) answer = await db.query(step.dump)
  else if (step.together) {
    const first = turn(step.together[0])
    await sleep(20)
    answer = await Promise.all([first, ...step.together.slice(1).map(turn)])
  } else answer = await turn(step.turn)
  process.stdout.write(`${JSON.stringify({ answer, calls })}\n`)
}
await db.close()
