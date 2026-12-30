// Builds a memory with archived projects in argv[2] and prints what 1.0.3 lets each read see.
import { join } from "node:path"
import { randomUUID } from "node:crypto"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryStore, assertWritableEntityTargets } = await load("store.js")
const { MemoryError } = await load("contracts.js")
const { projectReadScope, setProjectArchive, visibleEntity, visibleFragment, visibleProject, containsHiddenFragments } = await load("projects/archive.js")

const directory = process.argv[2]
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()
const store = new MemoryStore(db, directory)
const entity = async (kind, title, project_ids = [], data = {}) => (await store.create({ kind, title, project_ids, data })).id
const active = await entity("project", "Activo"), old = await entity("project", "Viejo"), older = await entity("project", "Más viejo"), gone = await entity("project", "Unificado")
await db.query("UPDATE entities SET data=$2 WHERE id=$1", [gone, { merged_into: active }])
const notes = [await entity("note", "Suelta"), await entity("note", "De activo", [active]), await entity("note", "De viejo", [old]), await entity("note", "De ambos", [active, old]), await entity("note", "De dos viejos", [old, older])]
const versions = [], fragments = []
for (const [title, owners] of [["Todo viejo", [[old], [old]]], ["Mezcla", [[active], [old], [older], [active, old], []]], ["Libre", [[], []]]]) {
  await store.ingest({ external_id: title, kind: "document", title, fragments: owners.map((project_ids, i) => ({ text: `${title} ${i}`, ...(project_ids.length ? { project_ids } : {}) })), project_ids: title === "Todo viejo" ? [old] : [] })
  const [version] = await db.query("SELECT v.id,s.entity_id FROM versions v JOIN sources s ON s.id=v.source_id WHERE s.external_id=$1", [title])
  versions.push(version.id); notes.push(version.entity_id)
  fragments.push(...(await db.query("SELECT id FROM fragments WHERE version_id=$1 ORDER BY ordinal", [version.id])).map(({ id }) => id))
}
const tasks = [], schedules = [], runs = []
for (const project of [null, active, old]) {
  tasks.push(randomUUID()); schedules.push(randomUUID()); runs.push(randomUUID())
  await db.query("INSERT INTO tasks(id,project_id,kind,title,status,created_by,updated_by) VALUES($1,$2,'pending','t','todo','u','u')", [tasks.at(-1), project])
  await db.query(`INSERT INTO schedules(id,scope,project_id,template,template_version,kind,title,recurrence,delivery,misfire,grace_minutes,target_key,state,created_by_kind)
    VALUES($1,$2,$3,'reminder',1,'notice','s','{}','{}','skip',1,$1,'paused','human')`, [schedules.at(-1), project ? "project" : "owner", project])
  await db.query("INSERT INTO schedule_runs(id,schedule_id,scheduled_for,schedule_revision,definition,trigger,state,phase) VALUES($1,$2,now(),1,'{}','clock','pending','collect')", [runs.at(-1), schedules.at(-1)])
}
await setProjectArchive(store, old, { state: "archived", version: 0 })
await setProjectArchive(store, older, { state: "archived", version: 0 })

const cases = [["list_entities", null], ["list_entities", 5], ["list_entities", "ab"], ["list_entities", [old]], ["search", {}], ["search", { project_state: "archived" }], ["search", { project_state: null }],
  ["search", { project_state: "other" }], ["list_entities", { kind: "project" }], ["list_entities", { project_state: "archived", kind: "project", limit: 3 }], ["list_entities", { kind: "project", project_id: "" }]]
const missing = randomUUID()
for (const state of [undefined, "active", "archived"]) {
  const scope = state ? { project_state: state } : {}
  for (const project of [active, old, older, gone, missing, "x", "", null, 7]) {
    cases.push(["search", { ...scope, project_id: project }], ["search", { ...scope, archive_project_id: project }], ["list_entities", { ...scope, kind: "project", project_id: project }], ["get_entity", { ...scope, id: project }])
    for (const id of [notes[1], notes[2], notes[4]]) cases.push(["get_entity", { archive_project_id: project, ...scope, id }], ["search", { project_id: project, entity_id: id, ...scope }])
  }
  for (const id of [...notes, missing, null, 3]) cases.push(["get_entity", { ...scope, id }], ["fragments", { ...scope, entity_id: id }], ["list_records", { ...scope, collection_id: id, id: notes[2] }], ["search", { ...scope, id }])
  for (const id of [...tasks, missing, null, {}]) cases.push(["get_task", { ...scope, id }], ["get_task", { ...scope, id, project_id: old }])
  for (const id of [...schedules, missing, 4]) cases.push(["schedule_get", { ...scope, schedule_id: id }], ["schedule_get", { ...scope, schedule_id: id, run_id: runs[2] }], ["schedule_get", { ...scope, project_id: old, schedule_id: id }])
  for (const id of [...runs, missing, 4]) cases.push(["schedule_runs", { ...scope, run_id: id }], ["schedule_runs", { ...scope, run_id: id, schedule_id: schedules[1] }])
  for (const id of [...versions, missing, 4]) for (const operation of ["get_file", "transcript"]) cases.push([operation, { ...scope, version_id: id }], [operation, { ...scope, version_id: id, archive_project_id: old }])
  for (const id of [...fragments, missing, 4]) cases.push(["get_evidence", { ...scope, fragment_id: id }])
}
const ids = async (sql) => (await db.query(sql)).map(({ id }) => id)
const seen = async () => ({
  entities: await ids(`SELECT id FROM entities e WHERE ${visibleEntity("e.id")} ORDER BY id`), projects: await ids(`SELECT id FROM entities e WHERE e.kind='project' AND ${visibleProject("e.id")} ORDER BY id`),
  fragments: await ids(`SELECT id FROM fragments f WHERE ${visibleFragment("f.id")} ORDER BY id`), partial: await ids(`SELECT id FROM versions v WHERE ${containsHiddenFragments("v.id")} ORDER BY id`),
})
const attempt = async (work) => { try { return await work() } catch (error) { return error instanceof MemoryError ? [error.statusCode, error.message] : [500, "error interno"] } }
const reads = []
for (const [operation, raw] of cases) for (const owner of [true, false])
  reads.push([operation, raw, owner, await attempt(() => projectReadScope(db, operation, raw, owner, async (args) => ({ args, seen: await seen() })))])
const writes = []
for (const raw of [undefined, null, [], "x", {}, { id: active }, { id: gone }, { id: gone.toUpperCase() }, { project_ids: [active, 4, gone] }, { project_ids: gone }, { to_id: gone, from_id: active }, { entity_id: "x", project_id: missing }, { other: gone }, [gone]])
  writes.push([raw ?? null, await attempt(async () => { await assertWritableEntityTargets(db, raw); return "writable" })])
await db.close()
process.stdout.write(JSON.stringify({ reads, writes }), () => process.exit(0))
