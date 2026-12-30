// A 1.0.3 hub with channels between hubs, over a synthetic memory and a DHT of this machine only.
// Takes one JSON command per line on stdin and answers each with one JSON line.
import { EventEmitter } from "node:events"
import { mkdirSync, mkdtempSync } from "node:fs"
import { createRequire } from "node:module"
import { tmpdir } from "node:os"
import { join } from "node:path"
import readline from "node:readline"
import { pathToFileURL } from "node:url"

const repository = process.env.REPOSITORY
const load = (path) => import(pathToFileURL(`${repository}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryStore } = await load("store.js")
const { Vault } = await load("config.js")
const { SharedPublications } = await load("sharing/publications.js")
const { SharedNetwork } = await load("sharing/network.js")
const { createInterhubServices } = await load("interhub/services.js")
const { InterhubTools } = await load("interhub/tools.js")
const { interhubRoutes } = await load("interhub/routes.js")
const { LocalChat } = await load("agents/local-chat.js")
const DHT = createRequire(`${repository}/packages/memory/dist/sharing/network.js`)("hyperdht")

const loopback = { ephemeral: false, firewalled: false, host: "127.0.0.1" }
const bootstrap = new DHT({ ...loopback, port: 0, bootstrap: [] })
await bootstrap.fullyBootstrapped()
const port = bootstrap.address().port
const nodes = [0, 1].map(() => new DHT({ ...loopback, bootstrap: [{ host: "127.0.0.1", port }] }))
await Promise.all(nodes.map((node) => node.fullyBootstrapped()))

const directory = mkdtempSync(join(tmpdir(), "interhub-reference-"))
const folder = join(directory, "work")
mkdirSync(folder)
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()
const vault = new Vault(directory)
vault.save("sharing-identity", { seed: Buffer.alloc(32, 1).toString("base64url"), name: "owner" })
let dirty = () => {}
const store = new MemoryStore(db, directory, () => dirty())
const sharing = new SharedPublications(store)
dirty = () => sharing.markDirty()
await db.query("INSERT INTO settings(key,value) VALUES('sharing-network',$1)",
  [JSON.stringify({ enabled: true, bootstrap: [`127.0.0.1:${port}`], bind_host: "127.0.0.1" })])
const network = new SharedNetwork(sharing)
const events = new EventEmitter()
const hub = createInterhubServices(store, { network, events, enabled: () => true })
await hub.ready
await network.start()
const tools = new InterhubTools(new LocalChat(store), () => hub)
// The handlers of the console routes, without a server.
const routes = {}
interhubRoutes({ get: (path, _options, handler) => { routes[path] = handler } },
  { get: async () => ({ operations: { interhub: hub } }) }, async () => {}, () => {})

const rows = (query, values = []) => db.query(query, values)
const texts = async (query, values) => (await rows(query, values)).map((row) => row.text)

const commands = {
  // A local channel with its leader and one more session.
  async agents({ agents }) {
    for (const statement of agents) await rows(statement.sql.replaceAll("$FOLDER", folder), statement.values ?? [])
    return {}
  },
  // With `under`, a project of this memory alone under the id that another hub uses for its own.
  async share({ members, under, title }) {
    if (under) await rows("INSERT INTO entities(id,kind,title,data) VALUES($1,'project','Local','{}')", [under])
    const project = under ?? (await store.create({ kind: "project", title: title ?? "Shared by 1.0.3", data: {}, allow_duplicate: true })).id
    await sharing.create(project)
    for (const member of members ?? []) await db.transaction(() => sharing.changeMember(project, member, "maintainer", false))
    await network.tick()
    return { project }
  },
  async create({ caller, name, project }) {
    return hub.createChannel(caller, { name, projectId: project ?? null })
  },
  async join({ caller, code }) {
    return hub.joinChannel(caller, code)
  },
  async sql({ query, values }) {
    return { texts: await texts(query, values) }
  },
  async write({ statements }) {
    for (const statement of statements) await rows(statement.sql, statement.values ?? [])
    events.emit("change")
    return {}
  },
  async roster({ channel }) {
    return hub.roster(channel)
  },
  async escalate({ caller, channel, thread, message }) {
    return hub.escalate(caller, channel, thread, message)
  },
  async resolve({ caller, channel, thread, escalation }) {
    return hub.resolveEscalation(caller, channel, thread, escalation)
  },
  async rotate({ caller, channel, action }) {
    return hub.rotateCode(caller, channel, action)
  },
  async localAgent({ caller, channel, session, action }) {
    return hub.localAgent(caller, channel, session, action)
  },
  async tool({ operation, input, agent }) {
    return tools.call(operation, input, agent ?? undefined)
  },
  async route({ path, query, params }) {
    return routes[path]({ query, params }, { header: () => {} })
  },
  async tick() {
    await network.tick()
    return {}
  },
  async status() {
    const status = await network.status()
    return { connected: status.connected_peers, error: status.error }
  },
}

const answer = (value) => process.stdout.write(`${JSON.stringify(value)}\n`)
answer({ ready: true, port })
const lines = readline.createInterface({ input: process.stdin, crlfDelay: Infinity })
// A join waits for the other hub, which may need this one to tick meanwhile: commands overlap.
lines.on("line", (line) => {
  const request = JSON.parse(line)
  commands[request.do](request).then(
    (value) => answer({ id: request.id, ok: value }),
    (error) => answer({ id: request.id, refused: [error.statusCode ?? 500, error.message] }))
})
lines.on("close", async () => {
  hub.dispose?.()
  await network.stop()
  await db.close()
  for (const node of [...nodes, bootstrap]) await node.destroy()
  process.exit(0)
})
