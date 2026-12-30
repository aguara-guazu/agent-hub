// Answers the searches of the JSON of argv[3] with 1.0.3 over the memory of argv[2]. The vectors come with them.
import { readFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryError } = await load("contracts.js")
const { MemoryAI } = await load("ai.js")
const { defaultAI } = await load("config.js")
const { withArchivedProject } = await load("projects/archive.js")
const { searchMemory } = await load("projects/search.js")
const { globalSearch } = await load("projects/global-search.js")

const [, , directory, file] = process.argv
const { vectors, searches } = JSON.parse(readFileSync(file, "utf8"))
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()
let enabled = true
const embed = async ([text]) => {
  if (!vectors[text]) throw new Error("no vector")
  return [vectors[text]]
}
const ai = new MemoryAI(async () => ({ ...defaultAI, embeddings_enabled: enabled }), { directory }, fetch, {}, undefined, undefined, [], {}, { embed })
const answers = []
for (const { global, input, project, off } of searches) {
  enabled = !off
  // Within a transaction it measures every vector; outside, a rounded index may lose one near the last place.
  const run = () => db.transaction(() => (global ? globalSearch : searchMemory)(db, ai, input), "read")
  try { answers.push(await (project ? withArchivedProject(project, run) : run())) }
  catch (error) { answers.push({ refused: error instanceof MemoryError ? [error.statusCode, error.message] : [500, String(error)] }) }
}
process.stdout.write(JSON.stringify(answers), () => process.exit(0))
