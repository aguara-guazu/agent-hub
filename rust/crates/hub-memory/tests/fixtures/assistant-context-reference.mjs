// Runs the steps of argv[3] with the evidence retrieval of the 1.0.3 assistants over the memory of argv[2]; prints what each question finds.
import { readFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { retrieve } = await load("assistants/context.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()

for (const step of JSON.parse(readFileSync(steps, "utf8"))) {
  if (step.sql) {
    await db.query(step.sql)
    continue
  }
  let answer
  try {
    answer = await retrieve(db, {}, step.project, step.text, step.exclude)
  } catch (error) {
    answer = { error: error.message }
  }
  process.stdout.write(`${JSON.stringify(answer)}\n`)
}
await db.close()
