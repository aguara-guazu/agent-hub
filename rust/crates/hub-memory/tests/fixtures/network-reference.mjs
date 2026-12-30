// The other hub of a shared project: 1.0.3 over a synthetic memory, on a DHT of this machine only.
// Takes one JSON command per line on stdin and answers each with one JSON line.
import { mkdtempSync } from "node:fs"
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
const { UpdateHints } = await load("sharing/update-hint.js")
const { observeReceipts } = await load("sharing/events.js")
const DHT = createRequire(`${repository}/packages/memory/dist/sharing/network.js`)("hyperdht")

const loopback = { ephemeral: false, firewalled: false, host: "127.0.0.1" }
const bootstrap = new DHT({ ...loopback, port: 0, bootstrap: [] })
await bootstrap.fullyBootstrapped()
const port = bootstrap.address().port
const nodes = [0, 1].map(() => new DHT({ ...loopback, bootstrap: [{ host: "127.0.0.1", port }] }))
await Promise.all(nodes.map((node) => node.fullyBootstrapped()))

const directory = mkdtempSync(join(tmpdir(), "network-reference-"))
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
const hints = new UpdateHints(db, sharing, async () => { await network.refresh() }, () => {})
observeReceipts(store, (message) => hints.observe(message))
let project = null

const texts = async (query, values) => (await db.query(query, values)).map((row) => row.text)

const commands = {
  async share({ member }) {
    project = (await store.create({ kind: "project", title: "Shared", data: {} })).id
    await sharing.create(project)
    await db.transaction(() => sharing.changeMember(project, member, "maintainer", false))
    await network.start()
    return { project, invitation: await sharing.invitation(project) }
  },
  async say({ text }) {
    await sharing.message(project, text, new Date(Date.now() + 3_600_000).toISOString())
    await network.tick()
    return {}
  },
  async note({ title }) {
    await store.ingest({ provider: "manual", account: "me", external_id: title, kind: "document", title,
      project_ids: [project], fragments: [{ text: `${title} body` }] })
    await network.tick()
    return {}
  },
  async revoke({ member }) {
    await db.transaction(() => sharing.changeMember(project, member, "maintainer", false, true))
    await network.tick()
    return {}
  },
  // As a restored copy that lost one message.
  async forget({ text }) {
    await db.query("DELETE FROM shared_events WHERE payload->>'text'=$1", [text])
    return {}
  },
  async announce({ version }) {
    return hints.announce(version)
  },
  async hinted() {
    return { generation: await hints.generation() }
  },
  async tick() {
    await network.tick()
    return {}
  },
  async reconcile() {
    return { online: await network.reconcile() }
  },
  async state() {
    const status = await network.status()
    return {
      messages: await texts("SELECT payload->>'text' AS text FROM shared_events WHERE payload->>'kind'='message' ORDER BY text"),
      sources: await texts("SELECT e.title AS text FROM sources s JOIN entities e ON e.id=s.entity_id ORDER BY 1"),
      events: (await db.query("SELECT count(*) AS n FROM shared_events"))[0].n,
      connected: status.connected_peers,
      peers: status.peers.map(({ total, confirmed, state }) => ({ total, confirmed, state })),
      error: status.error,
    }
  },
}

const answer = (value) => process.stdout.write(`${JSON.stringify(value)}\n`)
answer({ ready: true, port })
const lines = readline.createInterface({ input: process.stdin, crlfDelay: Infinity })
for await (const line of lines) {
  const request = JSON.parse(line)
  try { answer({ ok: await commands[request.do](request) }) }
  catch (error) { answer({ error: error.message }) }
}
await network.stop()
await db.close()
for (const node of [...nodes, bootstrap]) await node.destroy()
process.exit(0)
