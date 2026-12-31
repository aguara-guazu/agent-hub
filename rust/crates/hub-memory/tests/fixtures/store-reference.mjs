// Runs the steps of argv[3] with the store of 1.0.3 over the memory of argv[2]; prints every answer and the final database.
// Ids and times are replaced by their order of appearance, so that two runs can be compared.
import { readFileSync, readdirSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryStore, canonical } = await load("store.js")
const { MemoryError } = await load("contracts.js")
const { setProjectArchive, withArchivedProject } = await load("projects/archive.js")
const { mergePeople, settleIdentityProposals } = await load("projects/people.js")
const { MemoryOperations } = await load("operations.js")
const { defaultAI, Vault } = await load("config.js")
const { refreshProjectTasks } = await load("projects/tasks.js")
const { tidyMemory } = await load("projects/memory-maintenance.js")
const { MemoryAI } = await load("ai.js")
const { runProjectJob } = await load("projects/jobs.js")

const [, , directory, steps] = process.argv
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()
/** Whether the last step said that something changed, and woke the job queue. */
let told = [false, false]
const store = new MemoryStore(db, directory, () => { told = [true, true] })
const vault = new Vault(directory)
/** Everybody outside answers what the last step `outside` says; `asked` is what they were asked. */
let says = {}, asked = []
const take = (key) => (says[key]?.length ? says[key].shift() : undefined)
const fetcher = async (url, { method, headers, body }) => {
  asked.push({ method, url, login: headers.Authorization ?? null, body: body ? JSON.parse(body) : null })
  const answer = take("web")
  if (!answer) throw new Error("no answer")
  const content = typeof answer.body === "string" ? answer.body : JSON.stringify(answer.body ?? null)
  return new Response(answer.status === 204 ? null : content, { status: answer.status, headers: answer.headers })
}
const jiraMcp = async ({ key, site, agentId, updatedMinutes }, onPage) => {
  asked.push({ key, site, agent: agentId ?? null, minutes: updatedMinutes ?? null })
  for (let page = take("pages"); page; page = take("pages")) {
    if (!page.site) throw new Error("no answer")
    await onPage(page.issues, page.site)
  }
}
const settings = async () => ({ ...defaultAI, ...(await db.query("SELECT value FROM settings WHERE key='ai'"))[0]?.value })
/** What people said, in a request about pairs of them. 1.0.3 skips numbers and may repeat them: it is compared as if it counted. */
const samples = (content) => (content.pairs ?? []).flatMap(({ a, b }) => [...a.samples, ...b.samples])
const model = async (url, { body: sent }) => {
  const body = JSON.parse(sent)
  if (url.endsWith("/api/embed")) return Response.json({ embeddings: await embed(body.input) })
  const [system, user] = body.messages, content = JSON.parse(user.content), said = samples(content)
  // "#2" in an answer is the second of them.
  const ids = said.map(({ id }) => id)
  said.forEach((sample, at) => { sample.id = `f${at + 1}` })
  asked.push({ model: body.model, messages: [system, { ...user, content: JSON.stringify(content) }], format: body.format ?? null, stream: false })
  const answer = take("model")
  if (answer === undefined) throw new Error("no answer")
  const text = JSON.stringify(answer).replace(/#(\d+)/g, (found, at) => ids[at - 1] ?? found)
  return Response.json(url.includes("deepseek")
    ? { choices: [{ finish_reason: "stop", message: { content: text } }], usage: { prompt_tokens: 3, completion_tokens: 4 }, model: "answered" }
    : { message: { content: text }, prompt_eval_count: 3, eval_count: 4, model: "answered" })
}
/** `query` only when the native model is asked. */
const embed = async (texts, query = null) => {
  asked.push({ embed: texts, query })
  if (says.deaf) throw new Error("no answer")
  return texts.map((text) => {
    const vector = Array(8).fill(0.25)
    for (let i = 0; i < text.length; i++) vector[text.charCodeAt(i) % 8] += (text.charCodeAt(i) >> 3) % 2 ? 1 : -1
    const size = Math.sqrt(vector.reduce((sum, x) => sum + x * x, 0))
    return vector.map((x) => x / size)
  })
}
const ai = new MemoryAI(settings, vault, model, {}, undefined, undefined, [], {}, { embed })
const operations = new MemoryOperations(store, ai, undefined, vault, fetcher, jiraMcp)
operations.networkGate = () => says.closed !== true
operations.sharing.message = async (project, text, _until, _member, _agent, _reply, agent) => {
  asked.push({ project, text, session: agent.session_id })
  if (text.includes("refused")) throw new MemoryError(403, "no")
}
// The other modules are compared where they are.
operations.projects.mediaCapabilities = async () => ({})
operations.jobsChanged = () => { told[1] = true }
const answers = [], notices = []
/** "@3.id" is that field of the answer of step 3; "@title:Ana" is the entity with that title; "@fixture:a" is a file next to this one.
    { "@times": [3, "a"] } is "aaa", and with anything but text a list of it. */
const lookup = async (reference) => {
  if (reference.startsWith("@fixture:")) return join(import.meta.dirname, reference.slice(9))
  if (reference.startsWith("@title:")) return (await db.query("SELECT id FROM entities WHERE title=$1 ORDER BY rid LIMIT 1", [reference.slice(7)]))[0]?.id
  if (reference.startsWith("@sql:")) return Object.values((await db.query(reference.slice(5)))[0] ?? {})[0]
  return reference.slice(1).split(".").reduce((value, key) => value?.[key], answers)
}
const fill = async (value) => {
  if (typeof value === "string" && value.startsWith("@")) return await lookup(value)
  if (Array.isArray(value)) return Promise.all(value.map(fill))
  if (value?.["@times"]) {
    const [times, item] = value["@times"]
    return typeof item === "string" ? item.repeat(times) : Array.from({ length: times }, () => item)
  }
  if (value && typeof value === "object") return Object.fromEntries(await Promise.all(Object.entries(value).map(async ([key, item]) => [key, await fill(item)])))
  return value
}
const run = {
  create: ([raw]) => store.create(raw, "tester"), update: ([id, raw]) => store.update(id, raw, "tester"), ingest: ([raw, indexOnly]) => store.ingest(raw, "tester", indexOnly),
  list: ([input, project]) => (project ? withArchivedProject(project, () => store.list(input)) : store.list(input)),
  detail: ([id, open, project]) => (project ? withArchivedProject(project, () => store.detail(id, open)) : store.detail(id, open)),
  fragments: ([id, input]) => store.fragments(id, input), link: ([raw]) => store.link(raw, "tester"), unlink: ([id]) => store.unlink(id, "tester"),
  assign: ([id, projects, person]) => store.assignFragment(id, projects, person, "tester"), add: ([id, raw]) => store.addRecord(id, raw), change: ([id, raw]) => store.updateRecord(id, raw),
  records: ([id, limit, offset, filter]) => store.records(id, limit, offset, filter), archive: ([id, raw]) => setProjectArchive(store, id, raw), original: ([id]) => store.original(id),
  merge: ([from, into]) => db.transaction((sql) => mergePeople(sql, from, into, "tester", "manual")).then(() => null), settle: () => db.transaction((sql) => settleIdentityProposals(sql)),
  call: ([operation, raw, actor, agent]) => operations.call(operation, raw, actor, agent),
  sql: ([query]) => db.query(query).then(() => null), rows: ([query]) => db.query(query),
  outside: ([next]) => { says = structuredClone(next); return null },
  asked: () => { const all = asked; asked = []; return all },
  secret: ([id, value]) => { vault.save(id, value); return null },
  refresh: ([id, sinceMinutes]) => refreshProjectTasks(store, vault, id, "assistant", { fetcher, jiraMcp, sinceMinutes: sinceMinutes ?? undefined }),
  // What happens when the job tells its progress for the `at`-th time.
  tidy: async ([payload, during]) => {
    const seen = [], stop = new AbortController()
    const result = await tidyMemory(store, await settings(), payload, stop.signal, async (value) => {
      if (seen.push(structuredClone(value)) !== during?.at) return
      if (during.sql) await db.query(during.sql)
      if (during.stop) stop.abort()
    })
    return [...seen, result]
  },
  job: async ([kind, payload, during, shared]) => {
    const seen = [], stop = new AbortController()
    const progress = async (value) => {
      if (seen.push(structuredClone(value)) !== during?.at) return
      if (during.sql) await db.query(during.sql)
      if (during.stop) stop.abort()
    }
    const services = { store, ai, loadSettings: settings, sharingEnabled: () => Boolean(shared), workerId: "worker" }
    try { return { seen, end: await runProjectJob(services, { id: "job-1", kind, payload }, stop.signal, progress) } } catch (error) {
      return { seen, refused: error instanceof MemoryError ? [error.statusCode, error.message] : [500, "error interno"] }
    }
  },
}
for (const [name, ...args] of JSON.parse(readFileSync(steps, "utf8"))) {
  // The lists are ordered by times of one millisecond, which Windows moves in steps of 16.
  await new Promise((resolve) => setTimeout(resolve, process.platform === "win32" ? 20 : 2))
  told = [false, false]
  try { answers.push((await run[name](await fill(args))) ?? null) } catch (error) { answers.push({ refused: error instanceof MemoryError ? [error.statusCode, error.message] : [500, "error interno"] }) }
  notices.push(told)
}
const tables = {}
for (const table of ["entities", "sources", "versions", "fragments", "fragment_projects", "links", "link_evidence", "evidence", "identities", "changes", "jobs", "collection_records", "record_evidence", "project_archive_state", "shared_source_sync", "rule_runs", "agent_sessions", "chat_channels", "job_history", "rules", "tasks", "task_events", "task_evidence", "agent_notes", "connectors"])
  tables[table] = await db.query(`SELECT * FROM ${table} ORDER BY rowid`)
let originals = []
try { originals = readdirSync(join(directory, "originals")).sort().map((name) => [name, canonical(JSON.parse(readFileSync(join(directory, "originals", name), "utf8"))) === readFileSync(join(directory, "originals", name), "utf8")]) } catch {}
await db.close()
process.stdout.write(JSON.stringify({ answers, notices, tables, originals }), () => process.exit(0))
