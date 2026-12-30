// The console of the shared projects and the update hints of 1.0.3 over synthetic memories.
//   <dir>           writes into <dir>/cases.json the requests of every case and what 1.0.3 answers,
//                   and into <dir>/case-N/memory the memory each case starts from.
//   restore <file>  restores the archive of <file> into a hub that has nothing and prints what is left.
// No case reaches any network: the only node of the DHT is a closed port of this machine.
import { cpSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs"
import { createRequire } from "node:module"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const repository = process.env.REPOSITORY
const load = (path) => import(pathToFileURL(`${repository}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryStore } = await load("store.js")
const { MemoryError } = await load("contracts.js")
const { Vault } = await load("config.js")
const { SharedPublications } = await load("sharing/publications.js")
const { SharedNetwork } = await load("sharing/network.js")
const { UpdateHints, registerUpdateHintRoutes, UPDATE_HINT_PREFIX } = await load("sharing/update-hint.js")
const { sharingRoutes } = await load("sharing/routes.js")
const { restoreProject } = await load("sharing/archive.js")
const { encodeInvitation } = await load("sharing/invitation-code.js")
const C = await load("sharing/crypto.js")
const Fastify = createRequire(`${repository}/packages/memory/dist/sharing/routes.js`)("fastify")

const [, , target, incoming] = process.argv
const scratch = mkdtempSync(join(tmpdir(), "console-reference-"))
const seed = (byte) => Buffer.alloc(32, byte).toString("base64url")
const NAMES = ["owner", "maintainer", "reader", "leaver"]
const people = await Promise.all(NAMES.map((name, index) => C.identity(seed(index + 1), name)))
const [, B, R, D] = people.map(C.publicIdentity)
const PROJECT = "3b0c2c8e-6a1e-4a53-9d0e-0b7f4d3a9a11"
const NETWORK = { enabled: true, bootstrap: ["127.0.0.1:1"], bind_host: "127.0.0.1" }

const template = join(scratch, "template.sqlite")
{
  const db = new MemoryDatabase(template)
  await db.migrate()
  await db.query("INSERT INTO settings(key,value) VALUES('sharing-network',$1)", [JSON.stringify(NETWORK)])
  await db.close()
}

async function open(directory, who) {
  const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
  await db.migrate()
  const vault = new Vault(directory)
  vault.save("sharing-identity", { seed: seed(who + 1), name: NAMES[who] })
  const store = new MemoryStore(db, directory, () => {})
  return { db, store, directory, vault, sharing: new SharedPublications(store) }
}
let opened = 0
async function memory(who) {
  const directory = join(scratch, `m${opened++}`)
  mkdirSync(directory)
  cpSync(template, join(directory, "memory-v1.sqlite"))
  return open(directory, who)
}
const texts = async (db, query) => (await db.query(query)).map((row) => row.text)

if (target === "restore") {
  const { archive, phrase, who } = JSON.parse(readFileSync(incoming, "utf8"))
  const world = await memory(who)
  let answer
  try { answer = { ok: await restoreProject(world.sharing, archive, phrase ?? undefined) } }
  catch (error) { answer = { error: error.message } }
  const found = JSON.stringify({ answer,
    messages: await texts(world.db, "SELECT payload->>'text' AS text FROM shared_events WHERE payload->>'kind'='message' ORDER BY 1"),
    sources: await texts(world.db, "SELECT e.title AS text FROM sources s JOIN entities e ON e.id=s.entity_id ORDER BY 1") })
  await world.db.close()
  await new Promise((done) => process.stdout.write(found, done))
  process.exit(0)
}

// The hub everyone else starts from: it owns the project and has something to export.
const owner = await memory(0)
await owner.db.query("INSERT INTO entities(id,kind,title,data) VALUES($1,'project','Synthetic','{}')", [PROJECT])
const created = await owner.sharing.create(PROJECT)
const change = async (to, role, revoke = false) => owner.db.transaction(() => owner.sharing.changeMember(PROJECT, to, role, false, revoke))
await change(B, "maintainer")
await change(R, "reader")
const later = () => new Date(Date.now() + 3_600_000).toISOString()
await owner.sharing.message(PROJECT, "for everyone", later())
await owner.sharing.message(PROJECT, "only for the maintainer", later(), B.id)
await owner.store.ingest({ provider: "manual", account: "me", external_id: "plan", kind: "document", title: "Plan",
  project_ids: [PROJECT], fragments: [{ text: "plan body" }] })
await owner.sharing.syncSources()
const invitation = await owner.sharing.invitation(PROJECT)
const code = encodeInvitation(invitation)
const phrase = (await owner.sharing.recoveryPhrase(PROJECT)).recovery_phrase
const otherPhrase = (await C.recovery()).phrase

/** Receipts another member publishes, as this hub receives them. */
const maintainer = await memory(1)
await maintainer.sharing.importInvitation(invitation)
const receipt = async (message, author = maintainer) => {
  const { id } = await author.sharing.append(PROJECT, { kind: "receipt", message, state: "read", agent: null })
  return (await author.sharing.events(PROJECT, 0, 1000)).find((row) => row.document.id === id).document
}
const hint = (digit) => `${UPDATE_HINT_PREFIX}${digit.repeat(32)}`
const hints = [await receipt(hint("a")), await receipt(hint("b")), await receipt(`${UPDATE_HINT_PREFIX}nope`), await receipt(hint("c"))]
// A second author, for the limit that counts all of them together.
const reader = await memory(2)
await reader.sharing.importInvitation(invitation)
hints.push(await receipt(hint("d"), reader))
// Hexadecimal, and one digit short.
hints.push(await receipt(`${UPDATE_HINT_PREFIX}${"e".repeat(31)}`))
await owner.db.close()
await maintainer.db.close()
await reader.db.close()

/** A second project, with a message of someone who was made a reader before the owner received it. */
const SECOND = "7d9a1f54-2c3b-4e8a-9b6d-5a1c0e2f4b33"
const second = await memory(0)
await second.db.query("INSERT INTO entities(id,kind,title,data) VALUES($1,'project','Second','{}')", [SECOND])
await second.sharing.create(SECOND)
const grant = (role) => second.db.transaction(() => second.sharing.changeMember(SECOND, R, role, false, false))
await grant("maintainer")
const demoted = await memory(2)
await demoted.sharing.importInvitation(await second.sharing.invitation(SECOND))
await demoted.sharing.message(SECOND, "written before losing the role", later())
const late = (await demoted.sharing.events(SECOND, 0, 100)).find((row) => row.payload.kind === "message").document
await grant("reader")
const secondInvitation = await second.sharing.invitation(SECOND)
await second.db.close()
await demoted.db.close()

const queries = {
  projects: "SELECT id,enabled,conflict FROM shared_projects ORDER BY id",
  events: "SELECT payload,received_from,applied FROM shared_events ORDER BY seq",
  policies: "SELECT count(*) AS n FROM shared_policies",
  entities: "SELECT kind,title,data FROM entities ORDER BY kind,title",
  settings: "SELECT key,value FROM settings WHERE key IN('sharing-network','update_hint') ORDER BY key",
}

const queriesState = async ({ db }) => {
  const tables = {}
  for (const [name, query] of Object.entries(queries)) tables[name] = await db.query(query)
  return tables
}

async function exported() {
  const world = await memory(0)
  await world.db.close()
  cpSync(owner.directory, world.directory, { recursive: true })
  return (await run(await open(world.directory, 0), [{ call: { operation: "export", project_id: PROJECT } }]))[0].body
}

async function run(world, steps) {
  const { db, sharing, vault } = world
  const network = new SharedNetwork(sharing)
  let offset = 0
  const logs = []
  const updates = new UpdateHints(db, sharing, async () => {}, (line) => logs.push(line), () => Date.now() + offset)
  const service = {
    vault,
    get: async () => ({ db, network, operations: { sharing, setSharedPaused: async (id, paused) => {
      await sharing.get(id)
      await db.query("UPDATE shared_projects SET enabled=$2 WHERE id=$1", [id, !paused])
      await network.tick()
      return { paused }
    } } }),
    resumeNetwork: async () => { await network.reconcile(); vault.delete("p2p-reconcile-pending"); return { resumed: true } },
  }
  const app = Fastify()
  app.setErrorHandler((error, _request, reply) => {
    if (process.env.TRACE) process.stderr.write(`${error.stack}\n`)
    const known = error instanceof MemoryError || error.statusCode < 500
    reply.code(known ? error.statusCode ?? error.status : 500).send({ error: known ? error.message : "" })
  })
  sharingRoutes(app, service, async () => {})
  registerUpdateHintRoutes(app, async () => updates, async () => {})

  const answers = []
  for (const step of steps) {
    let answer = {}
    if ("call" in step) {
      const response = await app.inject({ method: "POST", url: "/api/memory/sharing/call", payload: step.call })
      answer = { status: response.statusCode, body: response.json() }
    } else if ("hint" in step) {
      const response = await app.inject({ method: "GET", url: "/api/internal/update-hint", query: step.hint })
      answer = { status: response.statusCode, body: response.body ? response.json() : null }
    } else if ("announce" in step) {
      const response = await app.inject({ method: "POST", url: "/api/internal/update-hint/announce", payload: step.announce })
      answer = { status: response.statusCode, body: response.json() }
    } else if ("receive" in step) {
      await sharing.receive(step.receive, B.id)
    } else if ("sweep" in step) {
      await updates.sweep()
    } else if ("advance" in step) {
      offset += step.advance
    }
    answer.state = await queriesState(world)
    answer.logs = logs.splice(0)
    answers.push(answer)
  }
  await network.stop()
  await app.close()
  return answers
}

const folder = (name) => {
  const path = join(target, "folders", name)
  mkdirSync(path, { recursive: true })
  return path
}
const archive = await exported()
const call = (operation, rest = {}) => ({ call: { operation, ...rest } })
const on = (operation, rest = {}) => call(operation, { project_id: PROJECT, ...rest })
const restore = (rest = {}) => call("restore", { archive, ...rest })
const altered = { ...archive, created_at: "2020-01-01T00:00:00.000Z" }
// Signed by its exporter, but dated before the exporter was a member of anything it can show.
const { signature: _signature, ...unsigned } = { ...archive, exporter: people.map(C.publicIdentity)[3] }
const resigned = { ...unsigned, signature: C.signature(unsigned, people[3]) }
// Signed by the owner and readable by it, with whatever invitation and log it is given.
async function forged(project, sent, events) {
  const key = C.randomKey(), purpose = `archive:${project}`, root = sent.genesis.recovery
  const made = { format: archive.format, project, created_at: new Date().toISOString(), exporter: C.publicIdentity(people[0]), recovery: root,
    recipients: { [people[0].id]: await C.seal(key, people[0], purpose), [root.id]: await C.seal(key, root, purpose) },
    body: C.encrypt({ invitation: sent, events }, key, purpose) }
  return { ...made, signature: C.signature(made, people[0]) }
}
const mislabeled = await forged(PROJECT, secondInvitation, [])
const outranked = await forged(SECOND, secondInvitation, [late])

const cases = []
const add = (name, as, steps, from = "owner") => cases.push({ name, as, steps, from })
add("shows and renames", 0, [call("status"), call("rename", { name: "  Another name " }), call("status"), call("rename", { name: " " })])
add("refuses", 0, [call("nothing"), call("status", { more: 1 }), on("pause"), call("create", { project_id: "x" }), on("create"),
  call("create", { project_id: "11111111-1111-4111-8111-111111111111" }), call("pause", { project_id: "11111111-1111-4111-8111-111111111111", paused: true }),
  call("network", { settings: { bootstrap: ["127.0.0.1:1"], bind_host: "localhost" } }), call("network", { settings: { bootstrap: "x" } }),
  on("member", { identity: D, role: "admin", invite: false }), on("member", { identity: { ...D, extra: 1 }, role: "reader", invite: false })])
add("manages members", 0, [on("member", { identity: D, role: "maintainer", invite: true }), on("member", { identity: D, role: "maintainer", invite: false, revoke: true }),
  on("member", { identity: B, role: "reader", invite: false }), on("recovery_phrase"), call("status")])
add("pauses", 0, [on("pause", { paused: true }), call("status"), on("pause", { paused: false }), call("status")])
add("configures", 0, [call("network", { settings: { bootstrap: ["127.0.0.1:1"], bind_host: "127.0.0.1", enabled: false } }), call("status")])
add("releases", 0, [call("resume_network"), call("status")])
add("reader has no phrase", 2, [on("recovery_phrase"), on("member", { identity: D, role: "reader", invite: false })])
add("joins", 1, [call("join", { invitation: code, folder: folder("joined") }), call("join", { invitation: code, folder: folder("joined") }),
  call("join", { invitation: "nonsense" }), call("join", { invitation: invitation, folder: "relative" }), call("status")], "blank")
add("restores as its exporter", 0, [restore({ folder: folder("restored") }), restore(), call("status")], "blank")
add("restores as a member without the phrase", 1, [restore({ folder: folder("member") }), call("status")], "blank")
add("restores with the phrase", 3, [restore({ folder: folder("recovered") }), restore({ phrase: "wrong words", folder: folder("recovered") }), restore({ phrase: otherPhrase, folder: folder("recovered") }),
  restore({ phrase }), restore({ phrase, folder: folder("recovered") }), call("status")], "blank")
const unknown = folder("refused")
add("refuses an archive", 1, [call("restore", { archive: altered, folder: unknown }), call("restore", { archive: { ...archive, project: "x" }, folder: unknown }),
  call("restore", { archive: { ...archive, extra: 1 }, folder: unknown }), call("restore", { archive: { ...archive, body: { ...archive.body, tag: "AAAAAAAAAAAAAAAAAAAAAA" } }, folder: unknown }),
  call("restore", { archive: { project: PROJECT }, folder: unknown }), call("restore", { archive: "text" }), call("restore", { archive: resigned, folder: unknown }), call("restore", { archive: resigned, phrase, folder: unknown })], "blank")
add("refuses a forged archive", 0, [call("restore", { archive: mislabeled, folder: unknown }), call("restore", { archive: outranked, folder: unknown }), call("status")], "blank")
add("hears hints", 0, [{ hint: {} }, { hint: { after: "0", wait: "10" } }, { receive: hints[0] }, { sweep: true }, { hint: { after: "0" } },
  { receive: hints[4] }, { sweep: true }, { hint: { after: "1" } },
  { receive: hints[1] }, { sweep: true }, { advance: 61_000 }, { receive: hints[2] }, { sweep: true }, { advance: 600_000 },
  { receive: hints[3] }, { sweep: true }, { receive: hints[5] }, { sweep: true }, { hint: { after: "1" } }, { hint: { after: "9" } }, { hint: { after: "-1" } }, { hint: { wait: "30000" } }, { sweep: true }])
add("announces", 0, [{ announce: { version: "1.2.3" } }, { announce: { version: "1.2.3" } }, { announce: { version: "1.2.2" } },
  { announce: { version: "01.2.3" } }, { announce: { version: "2.0.0", more: 1 } }, { announce: {} }, { announce: { version: "1.10.0" } }, { sweep: true }])

for (const [index, item] of cases.entries()) {
  const directory = join(target, `case-${index}`, "memory")
  mkdirSync(directory, { recursive: true })
  if (item.from === "owner") cpSync(owner.directory, directory, { recursive: true })
  else cpSync(template, join(directory, "memory-v1.sqlite"))
  const reference = await memory(item.as)
  await reference.db.close()
  cpSync(directory, reference.directory, { recursive: true })
  // Opening writes the identity of the case over the one that was copied.
  const world = await open(reference.directory, item.as)
  item.expected = await run(world, item.steps)
  await world.db.close()
}
writeFileSync(join(target, "cases.json"), JSON.stringify({ cases, queries, phrase, people: [people[0].id, B.id, R.id, D.id], project: PROJECT }))
process.exit(0)
