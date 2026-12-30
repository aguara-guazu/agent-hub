// The shared publications of 1.0.3 over synthetic memories.
//   <dir>  writes into <dir>/cases.json the steps of every case and what 1.0.3 answers, and into
//          <dir>/case-N/memory the memory each case starts from.
//   accept <file> receives the documents of <file> as the maintainer and prints what is left.
import { createHash, randomUUID } from "node:crypto"
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryStore } = await load("store.js")
const { MemoryError, parse } = await load("contracts.js")
const { Vault } = await load("config.js")
const { SharedPublications } = await load("sharing/publications.js")
const { prepareSharedProcessing, finishSharedProcessing } = await load("sharing/processing.js")
const { callSharing, sharingDefinitions } = await load("sharing/operations.js")
const { MemoryOperations } = await load("operations.js")
const C = await load("sharing/crypto.js")

const [, , target, incoming] = process.argv
const scratch = mkdtempSync(join(tmpdir(), "publications-reference-"))
const template = join(scratch, "template.sqlite")
{
  const db = new MemoryDatabase(template)
  await db.migrate()
  await db.close()
}

const seed = (byte) => Buffer.alloc(32, byte).toString("base64url")
const NAMES = ["owner", "maintainer", "reader", "leaver"]
const people = await Promise.all(NAMES.map((name, index) => C.identity(seed(index + 1), name)))
const [, B, R, D] = people.map(C.publicIdentity)
const PROJECT = "3b0c2c8e-6a1e-4a53-9d0e-0b7f4d3a9a11"
const sha = (text) => createHash("sha256").update(text).digest("hex")

let opened = 0
async function open(directory, who) {
  const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
  await db.migrate()
  const vault = new Vault(directory)
  vault.save("sharing-identity", { seed: seed(who + 1), name: NAMES[who] })
  const store = new MemoryStore(db, directory, () => {})
  return { db, store, directory, vault, sharing: new SharedPublications(store) }
}
async function memory(who) {
  const directory = join(scratch, `m${opened++}`)
  mkdirSync(directory)
  cpSync(template, join(directory, "memory-v1.sqlite"))
  return open(directory, who)
}

if (target === "accept") {
  const { team, via, documents } = JSON.parse(readFileSync(incoming, "utf8"))
  const world = await memory(1)
  await world.sharing.importInvitation(team)
  const received = []
  for (const item of documents) received.push(await world.sharing.receive(item, via))
  const applied = await world.sharing.applyPending()
  const titles = async (query) => (await world.db.query(query)).map((row) => row.title).sort()
  process.stdout.write(JSON.stringify({ received, applied,
    sources: await titles("SELECT e.title FROM sources s JOIN entities e ON e.id=s.entity_id"),
    facts: await titles("SELECT title FROM entities WHERE kind='fact'"),
    collections: await titles("SELECT title FROM entities WHERE kind='collection'"),
    tasks: await titles("SELECT title FROM tasks"),
    files: (await world.db.query("SELECT count(*) AS n FROM entities WHERE data->>'$.attachment.sha256' IS NOT NULL"))[0].n }))
  await world.db.close()
  rmSync(scratch, { recursive: true, force: true })
  process.exit(0)
}

const owner = await memory(0)
await owner.db.query("INSERT INTO entities(id,kind,title,data) VALUES($1,'project','Synthetic','{}')", [PROJECT])
await owner.sharing.create(PROJECT)
const change = async (to, role, invite) => {
  await owner.db.transaction(() => owner.sharing.changeMember(PROJECT, to, role, invite))
  return owner.sharing.invitation(PROJECT)
}
await change(B, "maintainer", true)
await change(R, "reader", false)
const team = await change(D, "maintainer", false)

const maintainer = await memory(1)
await maintainer.sharing.importInvitation(team)
const agent = { agent_id: "native:0123456789abcdef", cli_kind: "claude_code", client: "", session_id: "native:0123456789abcdef", cwd: null }

/** The document of what the maintainer contributes, as another hub receives it. */
const contributed = async (payload) => (await maintainer.sharing.append(PROJECT, payload)).id
const document = async (id) => (await maintainer.sharing.events(PROJECT, 0, 1000)).find((row) => row.document.id === id).document
const receivable = async (payload) => document(await contributed(payload))

const fact = (text, evidence, over = {}) => ({ text, category: "decision", evidence, ...over })
const publication = (over) => ({ kind: "publication", key: "k:new", previous: [], title: "Remote notes", source_kind: "document",
  fragments: [{ text: "first remote line", speaker: "Riley" }, { text: "second remote line", offset_ms: 1500 }], url: null, occurred_at: null,
  attachment: null, facts: [], agent: null, processing_key: null, ...over })
const attachment = (text) => ({ format: "agenthub-file-v1", filename: "note.txt", mime_type: "text/plain", size: text.length,
  sha256: sha(text), data_base64: Buffer.from(text).toString("base64") })
const table = (over) => ({ kind: "collection", title: "Remote risks", description: "From another hub",
  fields: [{ key: "name", label: "Name", type: "text", required: true }, { key: "weight", label: "Weight", type: "number", required: false }],
  rows: [{ key: "r1", values: { name: "Delay", weight: 3 } }, { key: "r2", values: { name: "Cost" } }], ...over })
const shared = (key, value, previous = []) => ({ kind: "object", key, previous, agent: null, value })

const fresh = await receivable(publication({ url: "https://example.test/remote", occurred_at: "2020-03-04T05:06:07.000Z",
  processing_key: "a".repeat(64), facts: [fact("Ship on Friday", [0], { model: "synthetic-model" }), fact("Budget is fixed", [1])] }))
const updated = await receivable(publication({ previous: [fresh.id], title: "Remote notes v2", url: "https://example.test/remote",
  fragments: [{ text: "first remote line", speaker: "Riley" }, { text: "changed line" }], facts: [fact("Ship on Monday", [1])] }))
const retitled = await receivable(publication({ previous: [updated.id], title: "Remote notes v3", url: "https://example.test/remote",
  fragments: [{ text: "first remote line", speaker: "Riley" }, { text: "changed line" }], facts: [fact("Ship on Monday", [1])] }))
const withFile = await receivable(publication({ key: "k:file", title: "Remote file", fragments: [{ text: "file body" }], attachment: attachment("file body"),
  facts: [fact("The file says so", [0])] }))
const likeLocal = await receivable(publication({ key: "k:local", title: "Design notes", fragments: [{ text: "alpha" }, { text: "beta", speaker: "Dana" }],
  facts: [fact("Alpha comes first", [0]), fact("Seeded fact", [0]), fact("No category", [1, 0], { category: "finding", model: "m1" })] }))
const ours = await receivable(publication({ key: "k:conflict", title: "Ours", fragments: [{ text: "one reading" }], facts: [fact("Left", [0])] }))
const theirs = await receivable(publication({ key: "k:conflict", title: "Theirs", fragments: [{ text: "other reading" }], facts: [fact("Right", [0])] }))
const unionA = await receivable(publication({ key: "k:union", title: "Union", facts: [fact("Same  words here", [0]), fact("Only in A", [0])] }))
const unionB = await receivable(publication({ key: "k:union", title: "Union", facts: [fact(" Same words here\u00a0", [0]), fact("Only in B", [1])] }))
const event = await receivable(publication({ key: "k:event", title: "Standup", source_kind: "event", fragments: [] }))
const risks = await receivable(shared("collection:remote", table({})))
const risksNext = await receivable(shared("collection:remote", table({ title: "Remote risks v2", rows: [{ key: "r1", values: { name: "Delay", weight: 5 } }] }), [risks.id]))
const chore = await receivable(shared("task:remote", { kind: "task", title: "Call the vendor", description: "", status: "todo", external_url: null }))
const choreA = await receivable(shared("task:remote", { kind: "task", title: "Call the vendor", description: "today", status: "done", external_url: "https://example.test/t/1" }, [chore.id]))
const choreB = await receivable(shared("task:remote", { kind: "task", title: "Call the other vendor", description: "", status: "blocked", external_url: null }, [chore.id]))
const note = await receivable({ kind: "message", text: "please look", agent: null, agent_label: "x", to_member: null, to_agent: null,
  expires_at: new Date(Date.now() + 3_600_000).toISOString(), reply_to: null, private_body: null, sender_body: null })
const everything = [fresh, updated, retitled, withFile, likeLocal, ours, theirs, unionA, unionB, event, risks, risksNext, chore, choreA, choreB, note]

/** Local sources, facts, tables and tasks of the person. */
async function furnish({ db, store }) {
  const ids = {}
  const ingest = (external_id, over) => store.ingest({ provider: "manual", account: "me", external_id, kind: "document", title: external_id,
    project_ids: [PROJECT], fragments: [{ text: `${external_id} body` }], ...over })
  const source = async (name, over) => {
    const imported = await ingest(name, over)
    ids[name] = imported.entity_id
    ids[`${name}:version`] = imported.version_id
    ids[`${name}:fragments`] = (await db.query("SELECT id FROM fragments WHERE version_id=$1 ORDER BY ordinal", [imported.version_id])).map((row) => row.id)
  }
  await source("design", { title: "Design notes", fragments: [{ text: "alpha" }, { text: "beta", speaker: "Dana" }] })
  await source("meeting", { kind: "meeting", title: "Kickoff", url: "https://example.test/m/1", occurred_at: "2020-05-01T10:00:00.000Z",
    fragments: [{ text: "hello", speaker: "Dana", offset_ms: 0 }, { text: "bye", speaker: "Sam", offset_ms: 900 }] })
  await source("file", { title: "Attached", fragments: [{ text: "hello" }], original: attachment("hello") })
  await source("partial", { title: "Half shared", fragments: [{ text: "public part" }, { text: "private part" }], original: attachment("public part private part") })
  await db.query("DELETE FROM fragment_projects WHERE fragment_id=$1 AND project_id=$2", [ids["partial:fragments"][1], PROJECT])
  await source("hidden", { title: "Nothing shared" })
  await db.query("DELETE FROM fragment_projects WHERE fragment_id=$1 AND project_id=$2", [ids["hidden:fragments"][0], PROJECT])
  await source("apart", { title: "Of no project", project_ids: [] })
  const known = async (title, data, evidence) => {
    const id = randomUUID()
    await db.query("INSERT INTO entities(id,kind,title,data) VALUES($1,'fact',$2,$3)", [id, title, JSON.stringify(data)])
    for (const fragment of evidence) await db.query("INSERT INTO evidence(entity_id,fragment_id) VALUES($1,$2)", [id, fragment])
  }
  const [first, second] = ids["design:fragments"]
  await known("Seeded fact", { text: "Seeded fact", category: "decision" }, [first])
  await known("No category", { text: "No category", model: "m1" }, [second, first])
  await known("Stale", { text: "Stale", stale: true }, [first])
  await known("Rejected", { text: "Rejected", review_state: "rejected" }, [first])
  await known("Not text", { text: 7 }, [first])
  await known("Elsewhere too", { text: "Elsewhere too", model: 3 }, [first, ids["meeting:fragments"][0]])
  await known("Numbered", { text: "Numbered", category: 12, stale: 0 }, [second])
  const person = (await store.create({ kind: "person", title: "Dana Synthetic", data: {} })).id
  ids.collection = (await store.create({ kind: "collection", title: "Risks", data: { description: "Ours", fields: [
    { key: "name", label: "Name", type: "text", required: true }, { key: "owner", label: "Owner", type: "entity" }] }, project_ids: [PROJECT] })).id
  await db.query("INSERT INTO links(id,from_id,to_id,type) VALUES($1,$2,$3,'project') ON CONFLICT DO NOTHING", [randomUUID(), ids.collection, PROJECT])
  await store.addRecord(ids.collection, { values: { name: "b", owner: person }, idempotency_key: "zeta" })
  await store.addRecord(ids.collection, { values: { name: "a" }, idempotency_key: "Alpha" })
  const task = async (name, kind, external) => {
    ids[name] = randomUUID()
    await db.query(`INSERT INTO tasks(id,project_id,kind,title,description,status,origin,external_site,external_key,external_url,created_by,updated_by)
      VALUES($1,$2,$3,$4,'About it','in_progress','manual',$5,$6,$7,'user','user')`,
    [ids[name], PROJECT, kind, name, external.site, external.key, external.url])
  }
  await task("ticket", "jira", { site: "synthetic.example.test", key: "SYN-1", url: "https://synthetic.example.test/SYN-1" })
  await task("chore", "pending", { site: "", key: null, url: null })
  return ids
}

const queries = {
  entities: "SELECT kind,title,data FROM entities",
  sources: "SELECT e.title,s.provider,s.account,s.external_id,s.url,(SELECT count(*) FROM versions v WHERE v.source_id=s.id) AS versions FROM sources s JOIN entities e ON e.id=s.entity_id",
  versions: "SELECT e.title,v.metadata FROM versions v JOIN sources s ON s.id=v.source_id JOIN entities e ON e.id=s.entity_id",
  fragments: "SELECT e.title,f.ordinal,f.text,f.offset_ms,p.title AS speaker FROM fragments f JOIN versions v ON v.id=f.version_id JOIN sources s ON s.id=v.source_id AND s.current_version_id=v.id JOIN entities e ON e.id=s.entity_id LEFT JOIN entities p ON p.id=f.speaker_id",
  evidence: "SELECT e.title,f.text FROM evidence ev JOIN entities e ON e.id=ev.entity_id JOIN fragments f ON f.id=ev.fragment_id",
  links: "SELECT a.title AS one,l.type,b.title AS other FROM links l JOIN entities a ON a.id=l.from_id JOIN entities b ON b.id=l.to_id",
  records: "SELECT e.title,r.idempotency_key,r.\"values\" AS content,r.origin FROM collection_records r JOIN entities e ON e.id=r.collection_id",
  tasks: "SELECT title,description,status,kind,origin,external_url,created_by,updated_by,project_id FROM tasks",
  jobs: "SELECT kind,state,payload->>'index_only' AS index_only FROM jobs",
  items: "SELECT i.item_key,e.title,i.heads,i.published_hash FROM shared_items i LEFT JOIN entities e ON e.id=i.entity_id",
  objects: "SELECT item_key,local_id,heads,published_hash FROM shared_objects",
  sync: "SELECT e.title,c.item_key,c.input_hash,c.heads,c.error,c.next_retry_at IS NULL AS settled FROM shared_source_sync c JOIN entities e ON e.id=c.entity_id",
  events: "SELECT id,payload,received_from,applied FROM shared_events",
}

async function state({ db }) {
  const tables = {}
  for (const [name, query] of Object.entries(queries)) tables[name] = await db.query(query)
  return tables
}

async function answer(world, step, answers) {
  const { sharing, db, store, vault } = world
  const eventOf = (value) => typeof value === "string" ? value : answers[value.of].ok.event_id
  const entityOf = async (value) => typeof value === "string" ? value
    : (await db.query("SELECT entity_id AS id FROM shared_items WHERE item_key=$1 UNION ALL SELECT local_id FROM shared_objects WHERE item_key=$1", [value.item]))[0]?.id ?? randomUUID()
  if ("receive" in step) return sharing.receive(step.receive, B.id)
  if ("apply" in step) return sharing.applyPending()
  if ("source" in step) {
    const { entity, key, agent } = step.source
    return sharing.source(PROJECT, await entityOf(entity), key ?? undefined, agent ?? undefined)
  }
  if ("publish" in step) {
    const { entity, key, agent } = step.publish
    return sharing.publish(PROJECT, await entityOf(entity), key ?? undefined, agent ?? undefined)
  }
  if ("resolve" in step) return sharing.resolve(PROJECT, step.resolve.key, eventOf(step.resolve.event), step.resolve.agent ?? undefined)
  if ("publications" in step) return sharing.publications(PROJECT)
  if ("contributors" in step) return sharing.contributors(PROJECT, step.contributors)
  if ("version" in step) return sharing.version(PROJECT, eventOf(step.version))
  if ("sync" in step) {
    const { published, retryAt } = await sharing.syncSources(step.sync.project ?? undefined, step.sync.limit)
    return { published, retry: retryAt !== null }
  }
  if ("pending" in step) return sharing.sourceSyncStatus(PROJECT)
  if ("turn" in step) {
    const work = await prepareSharedProcessing(store, step.turn.version, step.turn.config)
    if (work.defer) return { theirs: true }
    if (work.reusable) return { done: true }
    return { ours: work.work }
  }
  if ("finish" in step) { await finishSharedProcessing(store, answers[step.finish].ok.ours, true); return null }
  if ("tool" in step) {
    const { name, input, agent } = step.tool
    const parsed = parse(sharingDefinitions[name][1], input)
    const author = agent ? `agent:${agent.cli_kind || "mcp"}:${agent.session_id.slice(0, 8)}` : "user"
    return callSharing(sharing, undefined, name, parsed, author, agent ?? undefined)
  }
  if ("notice" in step) {
    const operations = new MemoryOperations(store, {}, undefined, vault)
    operations.networkGate = () => !vault.read("p2p-reconcile-pending")
    const { operation, raw, result, agent } = step.notice
    return operations.collaborationNotice(operation, raw, result, agent ?? undefined)
  }
  if ("tell" in step) {
    await sharing.message(PROJECT, step.tell.text, new Date(Date.now() + 86_400_000).toISOString(), undefined, undefined, undefined, step.tell.agent)
    return null
  }
  if ("restored" in step) { vault.save("p2p-reconcile-pending", true); return null }
  if ("open" in step) return !vault.read("p2p-reconcile-pending")
  if ("sql" in step) { await db.query(step.sql); return null }
  throw new Error("unknown step")
}

async function replay(world, steps) {
  const answers = []
  for (const step of steps) {
    try {
      answers.push({ ok: await answer(world, step, answers) ?? null })
    } catch (error) {
      if (process.env.TRACE) process.stderr.write(`${JSON.stringify(step).slice(0, 120)} ${error.stack}\n`)
      answers.push({ error: error instanceof MemoryError ? [error.statusCode, error.message] : [500, ""] })
    }
    answers.at(-1).state = await state(world)
  }
  return answers
}

const cases = []
const add = (name, as, plan, { furnished = true, member = true } = {}) => cases.push({ name, as, plan, furnished, member })
const config = (over = {}) => ({ extraction: "codex", extraction_model: "synthetic", extraction_reasoning_effort: "", ...over })
const receive = (...events) => events.map((item) => ({ receive: item }))
const apply = { apply: true }
const list = { publications: true }

add("materializes a source", 0, () => [...receive(fresh), apply, list, { contributors: "k:new" }, { version: fresh.id },
  { source: { entity: { item: "k:new" } } }, { publish: { entity: { item: "k:new" } } }, { publish: { entity: { item: "k:new" } } }, list,
  ...receive(updated), apply, list, { contributors: "k:new" }, apply, ...receive(retitled), apply, list, { sync: { limit: 50 } }])
add("materializes a file", 0, () => [...receive(withFile, event), apply, list, { version: withFile.id }, { source: { entity: { item: "k:file" } } },
  { publish: { entity: { item: "k:file" }, agent } }, { source: { entity: { item: "k:event" } } }])
add("meets the local copy", 0, () => [...receive(likeLocal), apply, list, { pending: true }, { sync: { limit: 50 } }, list, apply])
add("publishes first and receives after", 0, (ids) => [{ publish: { entity: ids.design } }, ...receive(likeLocal), apply, list, { publish: { entity: ids.design } }])
add("competing versions", 0, () => [...receive(ours, theirs), apply, list, { resolve: { key: "k:conflict", event: fresh.id } },
  { resolve: { key: "k:conflict", event: theirs.id, agent } }, list, { resolve: { key: "k:conflict", event: theirs.id } }, { contributors: "k:conflict" }])
add("merges what another hub extracted", 0, (ids) => [...receive(likeLocal), { publish: { entity: ids.design, key: "k:local" } }, list,
  { publish: { entity: ids.design } }])
add("facts of two hubs", 0, () => [...receive(unionA, unionB), apply, list, { publish: { entity: { item: "k:union" } } }, list])
add("tables and tasks of others", 0, () => [...receive(risks), apply, list, { publish: { entity: { item: "collection:remote" } } },
  ...receive(risksNext), apply, ...receive(chore), apply, ...receive(choreA, choreB), apply, list,
  { resolve: { key: "task:remote", event: chore.id } }, { resolve: { key: "task:remote", event: choreB.id, agent } }, list,
  { publish: { entity: { item: "task:remote" } } }, { version: risks.id }])
add("publishes the sources of the person", 0, (ids) => [
  { source: { entity: ids.design, agent } }, { source: { entity: ids.meeting } }, { source: { entity: ids.file } }, { source: { entity: ids.partial } },
  { source: { entity: ids.hidden } }, { source: { entity: ids.apart } }, { source: { entity: ids.collection } },
  { publish: { entity: ids.design, agent } }, { publish: { entity: ids.design } }, { publish: { entity: ids.meeting, key: "chosen:key" } },
  { publish: { entity: ids.meeting, key: "another:key" } }, { publish: { entity: ids.file } }, { publish: { entity: ids.partial } },
  { publish: { entity: ids.apart } }, { publish: { entity: randomUUID() } }, list, { version: { of: 7 } }, { contributors: "chosen:key" },
  { version: "0".repeat(64) }, { sql: "UPDATE entities SET data=json_set(data,'$.stale',json('false')) WHERE title='Stale'" },
  { publish: { entity: ids.design } }, list])
add("publishes tables and tasks", 0, (ids) => [{ publish: { entity: ids.collection, agent } }, { publish: { entity: ids.collection } },
  { publish: { entity: ids.ticket } }, { publish: { entity: ids.chore, key: "given" } }, { publish: { entity: ids.chore } }, list,
  { sql: "UPDATE tasks SET status='done' WHERE title='chore'" }, { publish: { entity: ids.chore } }, list, { version: { of: 0 } }, { version: { of: 7 } }])
add("scans the sources", 0, (ids) => [{ pending: true }, { sync: { limit: 2 } }, { pending: true }, { sync: { limit: 50 } },
  { sql: "UPDATE fragments SET text='alpha again' WHERE text='alpha'" }, { sync: { project: PROJECT, limit: 50 } }, { sync: { project: randomUUID(), limit: 50 } }, list,
  { sql: "UPDATE shared_source_sync SET next_retry_at=NULL" }, { sync: { limit: 1 } }, { publish: { entity: ids.design } }])
add("scans what was published by hand", 0, (ids) => [{ publish: { entity: ids.design } }, { publish: { entity: ids.meeting } },
  { sync: { limit: 50 } }, list])
add("scans a project in conflict", 0, () => [{ sql: "UPDATE shared_projects SET conflict='x'" }, { sync: { limit: 50 } }, { publish: { entity: randomUUID() } }])
add("takes turns", 0, (ids) => [{ turn: { version: ids["design:version"], config: config() } }, { publish: { entity: ids.design } },
  { turn: { version: ids["design:version"], config: config({ extraction: "disabled" }) } }, { turn: { version: ids["design:version"], config: config() } },
  { turn: { version: ids["design:version"], config: config() } }, { finish: 3 }, { turn: { version: ids["design:version"], config: config() } },
  { turn: { version: ids["design:version"], config: config({ extraction_model: "other" }) } }, { turn: { version: randomUUID(), config: config() } }, list])
add("reader", 2, (ids) => [{ publish: { entity: ids.design } }, { sync: { limit: 50 } }, ...receive(fresh), apply,
  { publish: { entity: { item: "k:new" } } }, { sql: `INSERT INTO shared_items(project_id,item_key,entity_id,heads) VALUES('${PROJECT}','r','${ids.design}','[]')` },
  { turn: { version: ids["design:version"], config: config() } }])
const tool = (name, input, who = agent) => ({ tool: { name, input: { project_id: PROJECT, ...input }, agent: who } })
add("tools", 0, (ids) => [...receive(note, ours, theirs), apply,
  tool("shared_status", {}, null), tool("publish_source", { entity_id: ids.design }), tool("publish_source", { entity_id: ids.collection, key: "t" }, null),
  tool("shared_version", { event_id: ours.id }), tool("shared_version", { event_id: note.id }), tool("resolve_shared", { key: "k:conflict", event_id: ours.id }),
  tool("send_message", { text: "  from a tool  ", expires_at: new Date(Date.now() + 3_600_000).toISOString(), to_member: B.id }),
  tool("send_message", { text: "no agent", expires_at: new Date(Date.now() + 3_600_000).toISOString() }, null),
  tool("read_messages", {}), tool("read_messages", { unread_only: true }), tool("read_messages", { limit: 1, offset: 1 }, null),
  tool("ack_message", { message_id: note.id, state: "handled" }), tool("ack_message", { message_id: note.id, state: "read" }, null),
  tool("claim_work", { key: "piece" }, null), tool("claim_work", { key: "piece" }),
  tool("shared_pause", { paused: true }), tool("shared_status", {}),
  tool("shared_status", { extra: true }), tool("shared_version", { event_id: "short" }), tool("claim_work", { key: "" }),
  tool("read_messages", { limit: 500 }), tool("publish_source", { entity_id: "nope" }),
  { tool: { name: "shared_status", input: { project_id: randomUUID() }, agent: null } }])
add("joins", 3, () => [{ tool: { name: "shared_join", input: { invitation: team, folder: join(target, "folder") }, agent: null } },
  { tool: { name: "shared_join", input: { invitation: team, folder: "relative/folder" }, agent } },
  { tool: { name: "shared_join", input: { invitation: { format: "other" }, folder: join(target, "folder") }, agent } },
  { tool: { name: "shared_join", input: { invitation: team, folder: join(target, "folder") }, agent } },
  { tool: { name: "shared_status", input: { project_id: PROJECT }, agent: null } }], { furnished: false, member: false })
// Each one comes from its own agent: a notice is not repeated to the same one.
let asking = 0
const noticed = (operation, raw, result = {}, who = { ...agent, agent_id: `asking-${asking++}` }) => ({ notice: { operation, raw, result, agent: who } })
add("tells the forum", 0, () => [{ open: true }, { tell: { text: "working on it", agent } }, tool("read_messages", {}, { ...agent, agent_id: "another" }),
  ...receive(note), noticed("context", { project_id: PROJECT }), { restored: true }, { open: true }, noticed("context", { project_id: PROJECT })])
add("notices", 0, (ids) => [noticed("context", { project_id: PROJECT }), ...receive(note),
  noticed("context", {}, { project: { id: PROJECT } }), noticed("context", { project_id: PROJECT }, {}, null), noticed("read_messages", { project_id: PROJECT }),
  noticed("get_entity", { id: PROJECT }, { entity: { id: PROJECT, kind: "project" } }),
  noticed("get_entity", { id: ids.design }, { entity: { id: ids.design, kind: "document" }, links: [{ type: "project", entity: { id: PROJECT, kind: "project" } }] }),
  noticed("list_versions", { entity_id: ids.design }), noticed("list_records", { collection_id: ids.collection }),
  noticed("get_file", { version_id: ids["design:version"] }), noticed("get_evidence", { fragment_id: ids["design:fragments"][0] }),
  noticed("get_task", { id: ids.chore }), noticed("list_versions", { entity_id: ids.apart }), noticed("search", { query: "x" }),
  noticed("context", { project_id: randomUUID() }),
  { sql: `INSERT INTO project_archive_state(project_id,archived_at,version) VALUES('${PROJECT}',now(),1)` }, noticed("context", { project_id: PROJECT })])

mkdirSync(join(target, "folder"), { recursive: true })
for (const [index, item] of cases.entries()) {
  const world = await memory(item.as)
  if (item.member) await world.sharing.importInvitation(team)
  const ids = item.furnished ? await furnish(world) : {}
  item.steps = item.plan(ids)
  item.known = (await world.db.query("SELECT id FROM entities UNION SELECT id FROM sources UNION SELECT id FROM versions UNION SELECT id FROM fragments UNION SELECT id FROM tasks")).map((row) => row.id)
  await world.db.close()
  const copy = join(target, `case-${index}`, "memory")
  mkdirSync(copy, { recursive: true })
  for (const name of ["memory-v1.sqlite", "memory-v1.sqlite-wal", "p2p-reservations.sqlite", "originals"]) {
    if (existsSync(join(world.directory, name))) cpSync(join(world.directory, name), join(copy, name), { recursive: true })
  }
  const again = await open(world.directory, item.as)
  item.expected = await replay(again, item.steps)
  await again.db.close()
  delete item.plan
}

await owner.db.close()
await maintainer.db.close()
writeFileSync(join(target, "cases.json"), JSON.stringify({ project: PROJECT, team, queries, fixed: [PROJECT, ...everything.map((item) => item.id)], cases }))
rmSync(scratch, { recursive: true, force: true })
process.exit(0)
