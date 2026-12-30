// Fills every table of a memory of 1.0.3 in the folder of argv[2] and leaves there its JSON copy as `copy.json`.
import { createHash } from "node:crypto"
import { mkdirSync, renameSync, writeFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase, vector } = await load("database.js")
const { MemoryStore, canonical, hash } = await load("store.js")
const { exportMemory, tables } = await load("backup.js")

const directory = process.argv[2]
const db = new MemoryDatabase(join(directory, "memory-v1.sqlite"))
await db.migrate()
const originals = Array.from({ length: 12 }, (_, n) => ({ title: `Reunión ${n} 😀 "ñ"`, b: { z: 1, a: [n, null, true] }, ñ: "é" }))
mkdirSync(join(directory, "originals"), { recursive: true })
for (const original of originals) writeFileSync(join(directory, "originals", `${hash(original)}.json`), canonical(original))

/** The columns whose values the schema does not list. */
const listed = {
  "chat_channels.kind": ["workspace", "virtual", "virtual", "interhub"],
  "chat_sessions.agent_id": ["agenthub-system", "a", "b", "agenthub-system"], "chat_sessions.cli_kind": ["hub", "kiro", "hub", "claude_code"],
  "chat_team_plans.state": ["prepared", "launched", "completed", "cancelled", "closing"],
  "chat_team_members.state": ["prepared", "workspace_intent", "workspace_created", "launch_intent", "accepted", "unknown", "joined", "failed", "paused"],
  "assistant_cases.state": ["open", "sending", "uncertain", "closed", "sent", "open"], "assistant_work.state": ["running", "queued", "blocked", "paused", "done"],
  "assistant_profiles.config": [{ active: true, other: 1 }, { active: false }, {}],
  "entities.data": [{ memory_state: "archived", search: "ñandú" }, { memory_state: "archived", merged_into: "x" }, { memory_state: "active" }, { a: [1, { b: null }] }],
  "embeddings.embedding": [[3, 4], [0, 0], [-0.1, 0.7]], "embeddings.dimension": [2], "assistant_portfolio_policy.singleton": [1],
  "connectors.enabled": [1], "versions.content_hash": originals.map(hash), "versions.original_path": originals.map((original) => `${hash(original)}.json`),
  "progress_checkpoints.continuation_count": [0, 1], "fragments.text": ["uno", "dos \t tres", "“cuatro” \\ \"cinco\"\n"],
}
const filled = {}
await db.transaction(async (sql) => {
  await sql.query("PRAGMA defer_foreign_keys=ON")
  const info = {}
  for (const table of tables) {
    const [{ sql: source }] = await sql.query("SELECT sql FROM sqlite_schema WHERE name=$1", [table])
    const columns = (await sql.query(`SELECT name,type,"notnull",pk FROM pragma_table_info('${table}')`)).filter(({ name }) => !["rid", "values_z", "values_version"].includes(name))
    const links = new Map((await sql.query(`SELECT "from","table","to" FROM pragma_foreign_key_list('${table}')`)).map((link) => [link.from, link]))
    const choices = new Map([...source.matchAll(/CHECK\(\s*(\w+) IN \(('[^)]*)\)/g)].map(([, name, list]) => [name, list.split(",").map((item) => item.replaceAll("'", ""))]))
    info[table] = { columns, links, choices }
  }
  const at = (list, n) => list[n % list.length]
  const cell = (table, column, n) => {
    const { links, choices } = info[table]
    const { name, type } = column
    const own = listed[`${table}.${name}`] ?? choices.get(name)
    const link = links.get(name)
    if (!column.notnull && !column.pk && (n + name.length) % 3 === 0) return null
    if (link) return at(existing.get(link.table) ?? [{}], n + (name === "to_id"))?.[link.to] ?? null
    if (own) return type === "JSON" ? JSON.stringify(at(own, n)) : type === "BLOB" ? vector(at(own, n)) : at(own, n)
    if (type === "JSON") return JSON.stringify([{ n, text: `ñ ${name}` }, [], { "😀": null, 1: 1.5 }][n % 3])
    if (type === "BOOLEAN") return n % 2
    if (type === "INTEGER" || type === "REAL") return type === "REAL" ? n + 0.25 : n + 1
    if (type === "TIMESTAMP") return new Date(Date.UTC(2026, 0, 1 + n, name.length)).toISOString()
    if (/(^|_)id$/.test(name)) {
      const digest = createHash("sha256").update(`${table}.${name}.${n}`).digest("hex")
      return `${digest.slice(0, 8)}-${digest.slice(8, 12)}-4${digest.slice(13, 16)}-8${digest.slice(17, 20)}-${digest.slice(20, 32)}`
    }
    return `${name} ${n}`
  }
  const existing = new Map()
  for (const table of tables) {
    const { columns } = info[table]
    const names = columns.map(({ name }) => `"${name}"`).join(",")
    let seq = 0
    for (let n = 0; n < 30; n++) {
      const values = columns.map((column) => (column.name === "seq" || (column.name === "id" && column.type === "INTEGER") ? ++seq : cell(table, column, n)))
      // One that its table does not admit, or that repeats another, stays out.
      const insert = `INSERT OR IGNORE INTO ${table}(${names}) VALUES(${values.map((_, index) => `$${index + 1}`).join(",")})`
      await sql.query(insert, values)
    }
    existing.set(table, await sql.query(`SELECT * FROM ${table}`))
  }
  // The references to a table that is filled later.
  await sql.query("UPDATE sources SET current_version_id=(SELECT id FROM versions WHERE source_id=sources.id LIMIT 1)")
  await sql.query("UPDATE chat_channels SET leader_id=(SELECT id FROM chat_sessions WHERE channel_id=chat_channels.id LIMIT 1)")
  const [broken] = await sql.query("PRAGMA foreign_key_check")
  if (broken) throw new Error(JSON.stringify(broken))
  for (const table of tables) filled[table] = Number((await sql.query(`SELECT count(*) AS n FROM ${table}`))[0].n)
})
const { id } = await exportMemory(new MemoryStore(db, directory))
await db.close()
renameSync(join(directory, "backups", `${id}.json`), join(directory, "copy.json"))
process.stdout.write(JSON.stringify(filled), () => process.exit(0))
