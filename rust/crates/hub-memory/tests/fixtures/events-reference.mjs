// The log of a shared project of 1.0.3 over synthetic memories.
//   build <dir>   writes the sequences of steps into <dir>/cases.json with what 1.0.3 answers, and an
//                 empty migrated memory into <dir>/empty.
//   accept <file> runs the steps of <file> and prints what 1.0.3 answers to them.
import { randomUUID } from "node:crypto"
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { DatabaseSync } from "node:sqlite"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryStore } = await load("store.js")
const { MemoryError } = await load("contracts.js")
const { Vault } = await load("config.js")
const { SharedPublications } = await load("sharing/publications.js")
const { resumeSequences } = await load("sharing/sequences.js")
const C = await load("sharing/crypto.js")

const [, , mode, target] = process.argv
const scratch = mkdtempSync(join(tmpdir(), "events-reference-"))
const template = join(scratch, "template.sqlite")
{
  const db = new MemoryDatabase(template)
  await db.migrate()
  await db.close()
}

const seed = (byte) => Buffer.alloc(32, byte).toString("base64url")
const NAMES = ["owner", "maintainer", "reader", "leaver", "stranger"]
const people = await Promise.all(NAMES.map((name, index) => C.identity(seed(index + 1), name)))
const [A, B, R, D, S] = people.map(C.publicIdentity)

let opened = 0
async function memory(who) {
  const directory = join(scratch, `m${opened++}`)
  mkdirSync(directory)
  copyFileSync(template, join(directory, "memory-v1.sqlite"))
  const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
  await db.migrate()
  const vault = new Vault(directory)
  vault.save("sharing-identity", { seed: seed(who + 1), name: NAMES[who] })
  const store = new MemoryStore(db, directory, () => {})
  return { db, store, directory, vault, sharing: new SharedPublications(store) }
}

const PROJECT = "3b0c2c8e-6a1e-4a53-9d0e-0b7f4d3a9a11"

function reservations(directory) {
  const db = new DatabaseSync(join(directory, "p2p-reservations.sqlite"))
  try {
    const rows = (table) => db.prepare(`SELECT kind,seq FROM ${table} ORDER BY kind,seq`).all().map((row) => [row.kind, Number(row.seq)])
    return { floors: rows("floors"), pending: rows("pending"), voided: rows("voided") }
  } catch { return null } finally { db.close() }
}

const state = async ({ db, directory }) => ({
  events: await db.query("SELECT seq,id,CAST(document AS TEXT) AS document,CAST(payload AS TEXT) AS payload,received_from FROM shared_events ORDER BY seq"),
  sequence: (await db.query("SELECT CAST(seq AS INTEGER) AS seq FROM sqlite_sequence WHERE name='shared_events'")).map((row) => Number(row.seq)),
  tracked: (await db.query("SELECT shared_events_seq AS seq FROM p2p_sequence_state")).map((row) => Number(row.seq)),
  positions: await db.query("SELECT signer,kind,origin_seq,at,event_id FROM p2p_signer_positions ORDER BY signer,kind"),
  voided: (await db.query("SELECT kind,seq FROM p2p_voided ORDER BY kind,seq")).map((row) => [row.kind, Number(row.seq)]),
  notices: await db.query("SELECT recipient FROM shared_notices ORDER BY recipient"),
  reservations: reservations(directory),
})

class Abort extends Error {}

async function run(world, step) {
  const { sharing, db, vault } = world
  try {
    if ("import" in step) return { ok: await sharing.importInvitation(step.import) }
    if ("receive" in step) return { ok: await sharing.receive(step.receive, step.via, step.archive) }
    if ("aborted" in step) {
      await db.transaction(async () => { await sharing.receive(step.aborted, step.via); throw new Abort() })
        .catch((error) => { if (!(error instanceof Abort)) throw error })
      return { ok: true }
    }
    if ("messages" in step) {
      const { agent, offset, limit, unread } = step.messages
      return { ok: await sharing.messages(PROJECT, agent ?? undefined, offset, limit, unread) }
    }
    if ("message" in step) {
      const { text, expires_at, to_member, to_agent, reply_to, agent } = step.message
      return { ok: await sharing.message(PROJECT, text, expires_at, to_member ?? undefined, to_agent ?? undefined, reply_to ?? undefined, agent ?? undefined) }
    }
    if ("receipt" in step) {
      const { message, state: to, agent } = step.receipt
      return { ok: await sharing.receipt(PROJECT, message, to, agent ?? undefined) }
    }
    if ("notice" in step) return { ok: await sharing.notice(PROJECT, step.notice) }
    if ("claim" in step) return { ok: await sharing.claim(PROJECT, step.claim.key, step.claim.agent ?? undefined) }
    if ("events" in step) return { ok: await sharing.events(PROJECT, step.events.after, step.events.limit) }
    if ("heads" in step) return { ok: await sharing.publicationHeads(PROJECT, step.heads) }
    if ("floor" in step) { vault.save("p2p-sequence-floor", { local_seq: step.floor }); return { ok: true } }
    if ("sql" in step) { await db.query(step.sql); return { ok: true } }
    if ("resume" in step) { await db.transaction((sql) => resumeSequences(sql, vault)); return { ok: true } }
    throw new Error("unknown step")
  } catch (error) {
    return { error: error instanceof MemoryError ? [error.statusCode, error.message] : [500, ""] }
  }
}

async function replay({ as, steps }) {
  const world = await memory(as)
  const answers = []
  for (const step of steps) answers.push({ ...await run(world, step), state: await state(world) })
  await world.db.close()
  return answers
}

if (mode === "accept") {
  const cases = JSON.parse(readFileSync(target, "utf8"))
  const answers = []
  for (const item of cases) answers.push(await replay(item))
  process.stdout.write(JSON.stringify(answers))
  rmSync(scratch, { recursive: true, force: true })
  process.exit(0)
}

mkdirSync(join(target, "empty"), { recursive: true })
copyFileSync(template, join(target, "empty", "memory-v1.sqlite"))

const owner = await memory(0)
await owner.db.query("INSERT INTO entities(id,kind,title,data) VALUES($1,'project','Synthetic','{}')", [PROJECT])
await owner.sharing.create(PROJECT)
const change = async (to, role, invite, revoke = false) => {
  await owner.db.transaction(() => owner.sharing.changeMember(PROJECT, to, role, invite, revoke))
  return owner.sharing.invitation(PROJECT)
}
await change(B, "maintainer", true)
await change(R, "reader", false)
const team = await change(D, "maintainer", false)

const member = async (who) => {
  const world = await memory(who)
  await world.sharing.importInvitation(team)
  return world
}
const maintainer = await member(1), reader = await member(2), leaver = await member(3)

const soon = (ms) => new Date(Date.now() + ms).toISOString()
const agent = { agent_id: "native:0123456789abcdef", cli_kind: "claude_code", client: "", session_id: "native:0123456789abcdef", cwd: null }
const second = { agent_id: "other-agent", cli_kind: "", client: "Synthetic client", session_id: "session-0001", cwd: null }
const publication = (over = {}) => ({ kind: "publication", key: "doc:1", previous: [], title: "Title", source_kind: "document",
  fragments: [{ text: "one" }], url: null, occurred_at: null, attachment: null, facts: [], agent: null, processing_key: null, ...over })

const hello = await maintainer.sharing.message(PROJECT, "hello everyone", soon(3_600_000))
const all = await maintainer.sharing.events(PROJECT, 0, 100)
const authored = async (world, make) => {
  await make(world.sharing)
  const rows = await world.sharing.events(PROJECT, 0, 1000)
  return rows.at(-1).document
}
const greeting = all.at(-1).document
const whisper = await authored(maintainer, (s) => s.message(PROJECT, "only for the owner", soon(3_600_000), A.id))
const toAgent = await authored(maintainer, (s) => s.message(PROJECT, "for one agent", soon(3_600_000), A.id, agent.agent_id, hello.id))
const elsewhere = await authored(maintainer, (s) => s.message(PROJECT, "not for the owner", soon(3_600_000), R.id))
const lapsed = await authored(maintainer, (s) => s.message(PROJECT, "short lived", soon(1500)))
const published = await authored(maintainer, (s) => s.append(PROJECT, publication()))
const newer = await authored(maintainer, (s) => s.append(PROJECT, publication({ previous: [published.id], title: "Second" })))
const claimed = await authored(maintainer, (s) => s.claim(PROJECT, "extract:1"))
const acknowledged = await authored(maintainer, (s) => s.receipt(PROJECT, hello.id, "read"))
const fromReader = await authored(reader, async (s) => {
  await s.receive(greeting, B.id)
  await s.receipt(PROJECT, greeting.id, "handled")
})

const first = await authored(leaver, (s) => s.message(PROJECT, "before leaving, confirmed", soon(3_600_000)))
const lost = await authored(leaver, (s) => s.message(PROJECT, "before leaving, unseen", soon(3_600_000)))
await owner.sharing.receive(first, D.id)
const without = await change(D, "maintainer", false, true)

const latest = team.policies.at(-1)
const keys = await owner.sharing.keys(PROJECT)
function craft(author, payload, over = {}, policy = latest, key = keys[policy.epoch]) {
  const header = { project: PROJECT, policy: C.digest(policy), author: people[author].id, created_at: new Date().toISOString(), nonce: randomUUID(), ...over }
  const body = C.encrypt(payload, key, `event:${C.digest(header)}`)
  const unsigned = { ...header, body }
  return { ...unsigned, id: C.digest(unsigned), signature: C.signature(unsigned, people[author]) }
}
const plain = { kind: "message", text: "crafted", agent: null, agent_label: "x", to_member: null, to_agent: null, expires_at: soon(3_600_000), reply_to: null, private_body: null, sender_body: null }
const reordered = (event) => {
  const { signature, id, body, ...rest } = event
  return { signature, body: { tag: body.tag, ciphertext: body.ciphertext, nonce: body.nonce }, ...rest, id }
}
const sealed = (to) => C.seal({ text: "sealed", to_agent: null }, to, `message:${PROJECT}`)
const unreadable = craft(1, { ...plain, text: "[Mensaje privado]", to_member: A.id, private_body: await sealed(R), sender_body: await sealed(R) })
const ownToAgent = craft(0, { ...plain, text: "[Mensaje privado]", agent: agent.agent_id, to_member: B.id, to_agent: "z", private_body: await sealed(B), sender_body: await sealed(A) })

const refused = {
  "altered": { ...craft(1, plain), created_at: soon(-1) },
  "altered and already stored": { ...greeting, created_at: soon(-1) },
  "malformed and already stored": { ...greeting, extra: 1 },
  "unknown project": craft(1, plain, { project: "00000000-0000-4000-8000-000000000000" }),
  "altered of an unknown project": { ...craft(1, plain, { project: "00000000-0000-4000-8000-000000000000" }), author: "x" },
  "unknown policy": craft(1, plain, { policy: "0".repeat(64) }),
  "stranger": craft(4, plain),
  "older than its policy": craft(1, plain, { created_at: "2020-01-01T00:00:00.000Z" }),
  "from the future": craft(1, plain, { created_at: soon(86_400_000) }),
  "signature of another": { ...craft(1, plain), signature: craft(1, plain).signature },
  "key of another epoch": craft(1, plain, {}, latest, seed(9)),
  "reader writes": craft(2, plain),
  "payload outside its schema": craft(1, { kind: "message", text: "" }),
  "message without end": craft(1, { ...plain, expires_at: soon(40 * 86_400_000) }),
  "agent without member": craft(1, { ...plain, to_agent: "x" }),
  "long claim": craft(1, { kind: "claim", key: "k", agent: null, expires_at: soon(3_600_000) }),
  "publication without content": craft(1, publication({ fragments: [] })),
  "address of another protocol": craft(1, publication({ url: "ftp://example.test/x" })),
  "address that is not one": craft(1, publication({ url: "nothing" })),
}

const cases = []
const add = (name, as, steps) => cases.push({ name, as, steps })
const page = (over = {}) => ({ messages: { agent: null, offset: 0, limit: 50, unread: false, ...over } })
const from = (event, via = B.id) => ({ receive: event, via })
const setup = [{ import: team }, ...[greeting, whisper, toAgent, elsewhere, published, newer, claimed, acknowledged, fromReader].map((event) => from(event))]

add("receives", 0, [...setup, from(greeting), from(reordered(lapsed)), from(craft(1, plain, { origin_seq: 7 })), from(craft(1, plain, { origin_seq: 3 })), from(craft(1, plain)),
  { events: { after: 0, limit: 3 } }, { events: { after: 5, limit: 50 } }, { heads: "doc:1" }, { heads: "nothing" }])
for (const [name, event] of Object.entries(refused)) add(name, 0, [...setup, from(event)])
add("reads", 0, [...setup, page(), page({ agent }), page({ agent: second }), page({ offset: 1, limit: 2 }), page({ unread: true }),
  { receipt: { message: greeting.id, state: "read", agent: null } }, page(), page({ unread: true }),
  { receipt: { message: greeting.id, state: "read", agent: null } }, { receipt: { message: greeting.id, state: "handled", agent: null } },
  { receipt: { message: greeting.id, state: "read", agent: null } }, page(),
  { receipt: { message: toAgent.id, state: "handled", agent: second } }, { receipt: { message: toAgent.id, state: "handled", agent } }, page({ agent }),
  { receipt: { message: elsewhere.id, state: "read", agent: null } }, { receipt: { message: published.id, state: "read", agent: null } }])
add("a private message that does not open", 0, [...setup, from(unreadable), page(), page({ limit: 1 })])
add("receipt of the sending agent", 0, [...setup, from(ownToAgent, A.id), { receipt: { message: ownToAgent.id, state: "read", agent: second } },
  { receipt: { message: ownToAgent.id, state: "read", agent } }, page({ agent })])
add("notices", 0, [...setup, { notice: agent }, { notice: agent }, { notice: second }, from(lapsed), { notice: agent }, { receipt: { message: lapsed.id, state: "read", agent: null } }])
add("claims", 0, [...setup, { claim: { key: "extract:1", agent } }, { claim: { key: "extract:2", agent } }, { claim: { key: "extract:2", agent: second } }])
add("writes", 0, [...setup,
  { message: { text: "from this hub", expires_at: soon(3_600_000), agent: null } },
  { message: { text: "from an agent", expires_at: soon(3_600_000), agent } },
  { message: { text: "to a member", expires_at: soon(3_600_000), to_member: B.id, to_agent: "z", reply_to: greeting.id, agent: second } },
  { message: { text: "to nobody", expires_at: soon(3_600_000), to_member: S.id } },
  { message: { text: "agent without member", expires_at: soon(3_600_000), to_agent: "z" } },
  { message: { text: "ended", expires_at: soon(-3_600_000) } },
  page(), page({ agent }), page({ unread: true })])
add("reader", 2, [...setup, page(), { message: { text: "no", expires_at: soon(3_600_000) } }, { claim: { key: "k" } },
  { receipt: { message: greeting.id, state: "read", agent: null } }, page()])
add("revoked author with a confirmed contribution", 0, [{ import: team }, { import: without }, from(first, D.id), from(lost, D.id), page()])
add("revoked author in a backup", 0, [{ import: team }, { import: without },
  { receive: lost, via: D.id, archive: { policy_hash: C.digest(without.policies.at(-1)), policies: [C.digest(latest)], exported_at: soon(60_000) } },
  { receive: first, via: D.id, archive: { policy_hash: "0".repeat(64), policies: [C.digest(latest)], exported_at: soon(60_000) } }])
add("writes rolled back", 0, [{ import: team }, from(greeting), { aborted: whisper, via: B.id }, from(published), { aborted: newer, via: B.id },
  { resume: true }, from(newer), { sql: "DELETE FROM shared_events" }, { resume: true }, from(whisper),
  { sql: "INSERT INTO p2p_signer_positions(signer,kind,at,event_id,updated_at) VALUES('ghost','shared_events','2026-01-01T00:00:00.000Z','missing',now())" }, { resume: true }])
add("floor kept in the vault", 0, [{ import: team }, { floor: { shared_events: 40, interhub_events: 7 } }, { resume: true }, from(greeting)])
add("sequence behind the reservations", 0, [{ import: team }, from(greeting), from(whisper), { sql: "DELETE FROM shared_events" },
  { sql: "UPDATE sqlite_sequence SET seq=0 WHERE name='shared_events'" }, { sql: "UPDATE p2p_sequence_state SET shared_events_seq=0" }, from(published)])

for (const item of cases) {
  // The message that lives a moment and a half is read after it ended.
  if (item.name === "notices") await new Promise((resolve) => setTimeout(resolve, 1600))
  item.expected = await replay(item)
}
await owner.db.close()
writeFileSync(join(target, "cases.json"), JSON.stringify({ project: PROJECT, team, people: [A, B, R, D, S], cases }))
rmSync(scratch, { recursive: true, force: true })
process.exit(0)
