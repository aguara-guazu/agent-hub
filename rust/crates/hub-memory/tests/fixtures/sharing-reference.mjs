// The shared projects of 1.0.3 over synthetic memories.
//   build <dir>   writes the sequences of steps into <dir>/cases.json with what 1.0.3 answers, and an
//                 empty migrated memory into <dir>/empty.
//   accept <file> runs the steps of <file> and prints what 1.0.3 answers to them.
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryStore } = await load("store.js")
const { MemoryError } = await load("contracts.js")
const { Vault } = await load("config.js")
const { SharedPublications } = await load("sharing/publications.js")
const { encodeInvitation } = await load("sharing/invitation-code.js")
const C = await load("sharing/crypto.js")

const [, , mode, target] = process.argv
const scratch = mkdtempSync(join(tmpdir(), "sharing-reference-"))
const template = join(scratch, "template.sqlite")
{
  const db = new MemoryDatabase(template)
  await db.migrate()
  await db.close()
}

const seed = (byte) => Buffer.alloc(32, byte).toString("base64url")
const NAMES = ["owner", "maintainer", "reader", "delegate", "stranger"]
const people = await Promise.all(NAMES.map((name, index) => C.identity(seed(index + 1), name)))
const [A, B, R, D, S] = people.map(C.publicIdentity)

let opened = 0
/** A memory of one person. */
async function memory(who) {
  const directory = join(scratch, `m${opened++}`)
  mkdirSync(directory)
  copyFileSync(template, join(directory, "memory-v1.sqlite"))
  const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
  await db.migrate()
  new Vault(directory).save("sharing-identity", { seed: seed(who + 1), name: NAMES[who] })
  const store = new MemoryStore(db, directory, () => {})
  return { db, store, directory, sharing: new SharedPublications(store) }
}

const summary = async (db) => {
  const projects = await db.query("SELECT p.id,p.conflict,v.document AS policy FROM shared_projects p JOIN shared_policies v ON v.hash=p.policy_hash ORDER BY p.id")
  const policies = await db.query("SELECT count(*) AS n FROM shared_policies")
  const entities = await db.query("SELECT id,title,data FROM entities ORDER BY id")
  return {
    projects: projects.map((row) => ({
      id: row.id,
      conflict: row.conflict ?? null,
      revision: row.policy.revision,
      history: row.policy.history,
      supersedes: row.policy.supersedes.length,
      members: row.policy.members.map((m) => [m.identity.name, m.role, m.invite, m.revoked, m.expires_at === null]).sort(),
      wrapped: Object.keys(row.policy.keys).length,
      recovery: Object.keys(row.policy.recovery_keys).length,
    })),
    policies: Number(policies[0].n),
    entities: entities.map((row) => ({ id: row.id, title: row.title, data: row.data })),
  }
}

/** One step, answered as the other side answers it. Values that are random on each side are left out. */
async function run(world, step) {
  const { sharing, db } = world
  const atomically = (work) => db.transaction(work)
  try {
    if ("event" in step) {
      await db.query("INSERT INTO shared_events(id,project_id,document) VALUES($1,$2,'{}')", [step.event.id, step.event.project])
      return { ok: true }
    }
    if ("import" in step) return { ok: await sharing.importInvitation(step.import) }
    if ("accept" in step) return { ok: await sharing.acceptInvitation(step.accept, step.folder, step.phrase) }
    if ("change" in step) {
      const { project, to, role, invite, revoke } = step.change
      await atomically(() => sharing.changeMember(project, to, role, invite, revoke))
      return { ok: true }
    }
    if ("renew" in step) return { ok: await atomically(() => sharing.renew(step.renew.project, step.renew.hub)) }
    if ("recover" in step) return { ok: await atomically(() => sharing.recover(step.recover.project, step.recover.phrase)) }
    if ("phrase" in step) return { ok: (await atomically(() => sharing.recoveryPhrase(step.phrase))).recovery_phrase.split(" ").length }
    if ("member" in step) return { ok: (await sharing.member(step.member.project, step.member.write)).member.role }
    if ("create" in step) {
      const made = await sharing.create(step.create)
      return { ok: { project_id: made.project_id, words: made.recovery_phrase.split(" ").length, identity: made.identity } }
    }
    if ("rename" in step) return { ok: await sharing.rename(step.rename) }
    throw new Error("unknown step")
  } catch (error) {
    return { error: error instanceof MemoryError ? [error.statusCode, error.message] : [500, ""] }
  }
}

async function replay({ as, steps, seeded }) {
  const world = await memory(as)
  for (const entity of seeded ?? []) {
    await world.db.query("INSERT INTO entities(id,kind,title,data) VALUES($1,$2,$3,$4)", [entity.id, entity.kind, entity.title, JSON.stringify(entity.data)])
  }
  const answers = []
  for (const step of steps) answers.push({ ...await run(world, step), state: await summary(world.db) })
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
const folders = join(target, "folders")
const free = join(folders, "free"), taken = join(folders, "taken")
mkdirSync(free, { recursive: true })
mkdirSync(taken, { recursive: true })
writeFileSync(join(folders, "file"), "")

const PROJECT = "3b0c2c8e-6a1e-4a53-9d0e-0b7f4d3a9a11"
const seeded = [{ id: PROJECT, kind: "project", title: "Synthetic", data: { description: "d".repeat(9000) } }]
const owner = await memory(0)
for (const entity of seeded) {
  await owner.db.query("INSERT INTO entities(id,kind,title,data) VALUES($1,$2,$3,$4)", [entity.id, entity.kind, entity.title, JSON.stringify(entity.data)])
}
const { recovery_phrase: phrase } = await owner.sharing.create(PROJECT)
const invitation = () => owner.sharing.invitation(PROJECT)
const change = async (world, to, role, invite, revoke = false) => {
  await world.db.transaction(() => world.sharing.changeMember(PROJECT, to, role, invite, revoke))
  return world.sharing.invitation(PROJECT)
}
const initial = await invitation()
const withMaintainer = await change(owner, B, "maintainer", true)
const withReader = await change(owner, R, "reader", false)

const delegate = await memory(1)
await delegate.sharing.importInvitation(withReader)
const delegated = await change(delegate, D, "reader", false)

const revoked = await change(owner, B, "maintainer", false, true)

const fork = await memory(0)
await fork.sharing.importInvitation(withReader)
const forked = await change(fork, S, "reader", false)

const rescuer = await memory(4)
await rescuer.sharing.importInvitation(revoked, true)
await rescuer.db.transaction(() => rescuer.sharing.recover(PROJECT, phrase))
const recovered = await rescuer.sharing.invitation(PROJECT)

// Chains that break one rule each, signed by whoever would have to sign them.
const root = (await C.recovery(phrase)).identity
const [owns, maintains] = people
const last = withReader.policies.at(-1)
const stamp = (offset) => new Date(Date.parse(last.created_at) + offset).toISOString()
const child = (changes, signer = owns, parent = last) => {
  const { signature: _signature, ...body } = parent
  const next = { ...body, revision: parent.revision + 1, parent: C.digest(parent), issuer: signer.id, created_at: stamp(5), ...changes }
  return { ...next, signature: C.signature(next, signer) }
}
const members = (edit) => edit(structuredClone(last.members))
const at = (index, over) => members((list) => (Object.assign(list[index], over), list))
const day = 86_400_000
const broken = {
  "another project": child({ project: "00000000-0000-4000-8000-000000000000" }),
  "from the future": child({ created_at: new Date(Date.now() + day).toISOString() }),
  "repeated member": child({ members: members((list) => [...list, list[1]]) }),
  "without owner": child({ members: members((list) => list.slice(1)) }),
  "recovery for a reader": child({ recovery_keys: { ...last.recovery_keys, [R.id]: last.recovery_keys[A.id] } }),
  "reader that invites": child({ members: at(2, { invite: true }) }),
  "owner that expires": child({ members: at(0, { expires_at: stamp(day) }) }),
  "lease of a month": child({ members: at(2, { expires_at: stamp(30 * day) }) }),
  "lease without date": child({ members: at(2, { expires_at: null }) }),
  "supersedes without the root": child({ supersedes: ["x"] }),
  "signed by a stranger": child({}, people[4]),
  "wrong signature": { ...child({}), signature: child({ created_at: stamp(6) }).signature },
  "skipped revision": child({ revision: last.revision + 2 }),
  "wrong parent": child({ parent: "0".repeat(64) }),
  "older than its parent": child({ created_at: stamp(-500) }),
  "issuer without invite": child({ issuer: R.id }, people[2]),
  "delegate grants owner": child({ members: members((list) => [...list, { identity: D, role: "owner", invite: false, expires_at: null, revoked: false }]) }, maintains),
  "delegate grants invite": child({ members: members((list) => [...list, { identity: D, role: "maintainer", invite: true, expires_at: stamp(day), revoked: false }]) }, maintains),
  "delegate changes a member": child({ members: at(2, { role: "maintainer" }) }, maintains),
  "delegate drops a member": child({ members: members((list) => list.slice(0, 2)) }, maintains),
  "delegate changes recovery": child({ recovery_keys: { [A.id]: last.keys[A.id] } }, maintains),
  "delegate adds history": child({ history: ["a"] }, maintains),
  "root supersedes": child({ supersedes: [C.digest(last)] }, root),
  "unknown property": { ...child({}), extra: 1 },
}
const extend = (policy) => ({ ...withReader, policies: [...withReader.policies, policy] })

const cases = []
const add = (name, as, steps, extra = {}) => cases.push({ name, as, steps, ...extra })
const imports = (...packets) => packets.map((packet) => ({ import: packet }))
const member = (write) => ({ member: { project: PROJECT, write } })

add("the chain grows", 0, [...imports(initial, withMaintainer, withReader, delegated, revoked), member(true)])
add("older invitations change nothing", 0, imports(revoked, initial, withReader))
add("maintainer", 1, [...imports(withReader), member(true), { phrase: PROJECT }])
add("reader", 2, [...imports(withReader), member(false), member(true), { change: { project: PROJECT, to: D, role: "reader", invite: false, revoke: false } }])
add("revoked maintainer", 1, [...imports(revoked), member(false), { phrase: PROJECT }])
add("not for this identity", 4, imports(withReader))
add("diverged branches", 0, [...imports(delegated, forked), member(true), { phrase: PROJECT }, ...imports(forked, recovered), member(true)])
add("recovered chain", 4, [...imports(recovered), member(true), { phrase: PROJECT }])
add("without the recovery proofs", 0, imports(recovered, withReader))
add("another genesis", 0, imports(withReader, { ...withReader, genesis: { ...withReader.genesis, title: "Other" } }))
add("unknown format", 0, imports({ ...withReader, format: "x" }, { ...withReader, policies: [] }, { genesis: withReader.genesis }))
for (const [name, policy] of Object.entries(broken)) add(name, 0, imports(extend(policy)))
add("broken proof", 0, imports({ ...withReader, proofs: [child({ parent: "1".repeat(64) })] }))
add("wrong first policy", 0, imports({ ...initial, policies: [withReader.policies[1]] }))

add("owner changes members", 0, [
  ...imports(withReader),
  { event: { project: PROJECT, id: "second" } },
  { event: { project: PROJECT, id: "first" } },
  { change: { project: PROJECT, to: D, role: "maintainer", invite: true, revoke: false } },
  { renew: { project: PROJECT, hub: D.id } },
  { renew: { project: PROJECT, hub: A.id } },
  { renew: { project: PROJECT, hub: S.id } },
  { change: { project: PROJECT, to: D, role: "maintainer", invite: true, revoke: true } },
  { renew: { project: PROJECT, hub: D.id } },
  { change: { project: PROJECT, to: A, role: "reader", invite: false, revoke: false } },
  { change: { project: PROJECT, to: B, role: "owner", invite: true, revoke: false } },
  { change: { project: PROJECT, to: { ...S, id: "0".repeat(64) }, role: "reader", invite: false, revoke: false } },
])
add("delegate", 1, [
  ...imports(withReader),
  { event: { project: PROJECT, id: "unseen" } },
  { change: { project: PROJECT, to: D, role: "owner", invite: false, revoke: false } },
  { change: { project: PROJECT, to: D, role: "maintainer", invite: true, revoke: false } },
  { change: { project: PROJECT, to: R, role: "reader", invite: false, revoke: true } },
  { change: { project: PROJECT, to: D, role: "reader", invite: false, revoke: false } },
])
add("recovery phrase", 1, [
  ...imports(revoked),
  { recover: { project: PROJECT, phrase: "abandon ".repeat(23) + "art" } },
  { recover: { project: PROJECT, phrase: "not a phrase" } },
  { recover: { project: PROJECT, phrase: `  ${phrase.toUpperCase()}  ` } },
  member(true),
  { phrase: PROJECT },
])
add("superseded branches", 0, [...imports(revoked, forked), { recover: { project: PROJECT, phrase } }, ...imports(forked, revoked, withReader), member(true)])
add("joins with the phrase", 4, [{ accept: revoked, phrase }, member(true)], { fresh: true })
add("joins with another phrase", 4, [{ accept: revoked, phrase: "abandon ".repeat(23) + "art" }])
add("create", 0, [{ create: PROJECT }, { create: PROJECT }, { phrase: PROJECT }, { create: "00000000-0000-4000-8000-000000000001" }, { rename: "Renamed" }, member(true)], { seeded })

const occupied = { id: "8f9d3a60-1c1b-4a0e-8b1e-2a0f6f0e9c22", kind: "project", title: "Other", data: { folders: [taken] } }
const code = encodeInvitation(withReader)
add("folders", 1, [
  { accept: withReader },
  { accept: withReader, folder: "relative" },
  { accept: withReader, folder: join(folders, "missing") },
  { accept: withReader, folder: join(folders, "file") },
  { accept: withReader, folder: taken + "/" },
  { accept: code, folder: `${folders}/taken/../free` },
  { accept: code },
  { accept: code, folder: free },
  { accept: "ahinv1.broken" },
  { accept: `${code} ${code}` },
  { accept: JSON.stringify(withReader) },
], { seeded: [occupied] })

for (const item of cases) item.expected = await replay(item)
await owner.db.close()
writeFileSync(join(target, "cases.json"), JSON.stringify({ project: PROJECT, seeds: NAMES.map((_, i) => seed(i + 1)), names: NAMES, people: [A, B, R, D, S], phrase, cases }))
rmSync(scratch, { recursive: true, force: true })
process.exit(0)
