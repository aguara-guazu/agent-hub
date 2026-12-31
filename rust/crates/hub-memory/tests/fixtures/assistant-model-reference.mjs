// Runs the steps of argv[3] with the project model of the 1.0.3 assistants over the memory of argv[2]; prints what each turn asks and answers.
// The terminal turns run the `claude` of argv[4], which is never the one of the person.
import { existsSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { delimiter, dirname, join } from "node:path"
import { pathToFileURL } from "node:url"

let now = 0
const Real = Date
globalThis.Date = class extends Real {
  constructor(...given) {
    if (given.length) super(...given)
    else super(now)
  }
  static now() { return now }
}

const [, , directory, steps, programs] = process.argv
process.env.PATH = [programs, dirname(process.execPath), "/usr/bin", "/bin"].join(delimiter)
process.env.HOME = directory

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { projectModel, assessment, citationIds } = await load("assistants/context.js")
const { workAnswer } = await load("assistants/work.js")
const { chatAnswer } = await load("assistants/focused-chat.js")
const { profile } = await load("assistants/contracts.js")
const { MemoryError } = await load("contracts.js")
const { z } = await import(pathToFileURL(`${process.env.REPOSITORY}/node_modules/zod/index.js`).href)

const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()

const edits = z.object({
  ready: z.boolean(),
  criteria: z.array(z.string().max(500)).max(10),
  summary: z.string().max(1500),
  changes: z.array(z.object({ path: z.string(), before: z.string().min(1).max(12000), after: z.string().max(12000) })).max(24),
})
const schemaOf = ({ kind, citations }) => {
  const evidence = (citations ?? []).map((id) => ({ id }))
  if (kind === "assessment") return assessment.extend({ citations: citationIds(evidence) })
  if (kind === "work") return workAnswer.extend({ citations: citationIds(evidence) })
  return kind === "edits" ? edits : chatAnswer
}

let script = {}
let calls = []
let allowed = true
const ai = {
  forJob: () => ({
    async extract(prompt, input, schema) {
      calls.push(["extract", { prompt, input, schema: JSON.stringify(z.toJSONSchema(schema)) }])
      if (script.fail) throw new MemoryError(502, script.fail)
      const parsed = schema.safeParse(script.value)
      if (!parsed.success) throw new MemoryError(422, parsed.error.issues.map((i) => `${i.path.join(".")}: ${i.message}`).join("; "))
      return { value: parsed.data, usage: { model: "api-model", input_tokens: 7, output_tokens: 8 } }
    },
  }),
}
const model = projectModel(db, ai, () => allowed)
const record = join(programs, "record.json")

async function run(step) {
  if (step.clock) return void (now = Real.parse(step.clock))
  if (step.sql) return void (await db.query(step.sql))
  if (step.dump) return await db.query(step.dump)
  if (step.allowed !== undefined) return void (allowed = step.allowed)
  if (step.gap) return await model.gap(step.gap)
  if (step.external) return await model.external()
  const { role, project, prompt, input, expected, remote, owner } = step.turn
  writeFileSync(join(programs, "answer.json"), JSON.stringify(script.value ?? {}))
  rmSync(record, { force: true })
  try {
    return await model.run(role, project, profile.parse({}), prompt, input, schemaOf(expected), remote, new AbortController().signal, { owner, team: false })
  } finally {
    if (existsSync(record)) calls.push(["claude", JSON.parse(readFileSync(record, "utf8"))])
  }
}

for (const step of JSON.parse(readFileSync(steps, "utf8"))) {
  script = structuredClone(step.script ?? {})
  calls = []
  let answer
  try {
    answer = (await run(step)) ?? null
  } catch (error) {
    answer = { error: error.message }
  }
  process.stdout.write(`${JSON.stringify({ answer, calls })}\n`)
}
await db.close()
