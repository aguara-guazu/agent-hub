// Runs the steps of argv[3] with the chat of 1.0.3 over the memory of argv[2], one program for each agent of the file. Prints every answer.
import { readFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

// Every answer that leaves the module goes through this in `enrollmentView`.
const listed = (pending) => pending?.map(({ message_id, thread_id, created_at }) => ({ message_id, thread_id, created_at }))

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryStore } = await load("store.js")
const { MemoryError } = await load("contracts.js")
const { LocalChat } = await load("agents/local-chat.js")
const { LocalChatRuntime } = await load("agents/local-chat-runtime.js")
const { hubLog } = await load("report.js")

const [, , directory, file] = process.argv
const { agents, steps } = JSON.parse(readFileSync(file, "utf8"))
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()
const store = new MemoryStore(db, directory, () => {})
const on = { sharing: true, usage: true }
const chat = new LocalChat(store, 60_000, (id) => id !== "sharing" || on.sharing)
chat.usageEnabled = () => on.usage
let told = 0
chat.events.on("change", () => { told += 1 })

/** The programs of the computer, as the last round found them, and what each one was told. */
let world = {}, sent = []
const reached = (how, to, text) => {
  sent.push(`${to}: ${text}`)
  if (how === "busy") throw Object.assign(new Error("busy"), { retryLater: true })
  if (how === "uncertain") throw Object.assign(new Error("uncertain"), { retryable: false })
  if (how === "failed") throw new Error("failed")
  return true
}
const answered = (value) => { if (value === "fail") throw new Error("fail"); return value }
const runtime = new LocalChatRuntime(chat, async (conversation, text) => { reached(world.queue, conversation, text) },
  (agent) => !(world.refused ?? []).includes(agent),
  async () => {
    const born = answered(world.process)
    return born === "unknown" ? undefined : born === "gone" ? null : { parent: 1, started: born, command: "cli" }
  }, () => true,
  {
    wake: async (session, text) => reached(world.wake, session, text),
    connected: async () => answered(world.connected),
    readiness: async () => answered(world.readiness),
    activityAt: async () => world.output && { at: world.output.at, turn_id: world.output.turn },
  })
const history = hubLog(directory)
runtime.observer = ({ event, step, ...fields }) => history.event("chat", event, { step, ...fields })
const round = async (next) => {
  world = next
  sent = []
  const read = () => { try { return readFileSync(history.path, "utf8").split("\n") } catch { return [""] } }
  const before = read().length - 1
  await runtime.tick()
  return [sent.sort(), read().slice(before, -1).map((line) => JSON.parse(line))]
}

/** "@name.id" is a part of an answer that was kept, and "@sql:" the first value of a query. */
const kept = {}
const lookup = async (reference) => {
  if (reference.startsWith("@sql:")) return Object.values((await db.query(reference.slice(5)))[0] ?? {})[0] ?? null
  return reference.slice(1).split(".").reduce((value, key) => value?.[key], kept) ?? null
}
const fill = async (value) => {
  if (typeof value === "string" && value.startsWith("@")) return await lookup(value)
  if (Array.isArray(value)) return Promise.all(value.map(fill))
  if (value && typeof value === "object") {
    const filled = await Promise.all(Object.entries(value).map(async ([key, item]) => [key, await fill(item), item]))
    // What is not there is not asked for.
    return Object.fromEntries(filled.filter(([key, item, asked]) => !(item === null && typeof asked === "string" && key !== "expected_leader_id")))
  }
  return value
}
const run = {
  call: (agent, operation, input) => chat.call(operation, input, agents[agent]),
  hook: (agent, event) => chat.lifecycle(agents[agent], event).then(({ session, channel, team, pending }) => ({ session, channel, team, pending: listed(pending) })),
  managed: (session, event, at, turn) => chat.managedLifecycle(session, event, at, turn ?? undefined),
  remove: (input, user) => chat.deleteChannel(input, { user_id: user }),
  restore: (channel) => chat.restoreChannel(channel),
  designate: (input, user) => chat.designateCoordinator(input, user),
  kick: (input, user) => chat.kick(input, { user_id: user }),
  round,
  wait: (session, began) => runtime.wait(session, AbortSignal.timeout(150), began),
  switch: (next) => ({ ...Object.assign(on, next) }),
  sql: (query) => db.query(query).then(() => null),
  rows: (query) => db.query(query),
}
const answers = []
for (const [name, ...args] of steps) {
  const keep = run[name].length < args.length ? args.pop() : undefined
  // The lists are ordered by times of one millisecond.
  await new Promise((resolve) => setTimeout(resolve, process.platform === "win32" ? 20 : 2))
  told = 0
  let answer
  try { answer = (await run[name](...(await fill(args)))) ?? null } catch (error) {
    answer = { refused: error instanceof MemoryError ? [error.statusCode, error.message, error.code ?? null] : [500, "error interno", null], why: error instanceof MemoryError ? undefined : String(error.stack) }
  }
  if (keep) kept[keep] = JSON.parse(JSON.stringify(answer))
  answers.push([answer, told > 0])
}
await db.close()
process.stdout.write(JSON.stringify(answers), () => process.exit(0))
