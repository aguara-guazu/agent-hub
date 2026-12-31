// Runs the turns of argv[2] with the terminal of the 1.0.3 assistants and the programs of argv[3]; prints what each one gives.
import { existsSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const [, , steps, programs] = process.argv
const { environment, turns } = JSON.parse(readFileSync(steps, "utf8"))
for (const name of Object.keys(process.env)) if (name !== "REPOSITORY") delete process.env[name]
Object.assign(process.env, environment)

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { runAssistantTerminal } = await load("assistants/terminal.js")

const record = join(programs, "record.json")
for (const { input, script, cancel } of turns) {
  writeFileSync(join(programs, "script.json"), JSON.stringify(script))
  rmSync(record, { force: true })
  const { session, ...given } = input
  const stop = new AbortController()
  const timer = cancel ? setTimeout(() => stop.abort(), cancel) : undefined
  let answer
  try {
    const result = await runAssistantTerminal({ ...given, ...(session ? { sessionId: session } : {}), signal: stop.signal })
    answer = { value: result.value, session: result.sessionId ?? null, input: result.inputTokens, output: result.outputTokens }
  } catch (error) {
    answer = { error: error.message, code: error.code ?? null, transient: error.transient ?? false }
  }
  clearTimeout(timer)
  const ran = existsSync(record) ? JSON.parse(readFileSync(record, "utf8")) : null
  process.stdout.write(`${JSON.stringify({ answer, ran })}\n`)
}
