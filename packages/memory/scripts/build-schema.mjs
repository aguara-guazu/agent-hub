import { URL } from "node:url"
import { writeFile } from "node:fs/promises"
import { createHash } from "node:crypto"
import { SqliteEngine } from "../dist/database-engine.js"
import { migrations } from "../dist/migrations.js"

// Generate from an empty migrated database so upgrades and fresh profiles share one schema definition.
const engine = new SqliteEngine(":memory:", "writer")
try {
  engine.exec("BEGIN IMMEDIATE")
  for (const migration of migrations) engine.exec(migration)
  engine.exec("COMMIT")
  const schema = engine.db.prepare(`SELECT name,type,sql FROM sqlite_schema
    WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%'
    AND tbl_name NOT IN (SELECT name FROM pragma_table_list WHERE type='shadow')
    ORDER BY CASE type WHEN 'table' THEN 1 WHEN 'view' THEN 2 WHEN 'index' THEN 3 ELSE 4 END,rowid`).all()
  const rows = []
  for (const { name } of engine.db.prepare("SELECT name FROM pragma_table_list WHERE schema='main' AND type='table' AND name<>'sqlite_schema'").all()) {
    for (const row of engine.db.prepare(`SELECT * FROM "${name}"`).all()) {
      const values = Object.values(row).map(value => engine.db.prepare("SELECT quote(?) AS v").get(value).v)
      rows.push(`INSERT INTO "${name}" VALUES(${values.join(",")})`)
    }
  }
  const ddl = schema.filter(item => item.type !== "trigger").map(item => item.sql)
  const triggers = schema.filter(item => item.type === "trigger").map(item => item.sql)
  const sql = [...ddl, ...rows, ...triggers].join(";\n")
  const hash = createHash("sha256").update(JSON.stringify(migrations)).digest("hex")
  await writeFile(new URL("../dist/fresh-schema.json", import.meta.url), JSON.stringify({ hash, sql }))
} finally { engine.close() }
