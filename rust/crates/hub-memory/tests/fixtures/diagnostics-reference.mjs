// The redaction, the logs and the diagnostic report of 1.0.3 over the case of argv[3], in the memory of argv[2]. Prints JSON.
import { mkdirSync, readFileSync, readdirSync, statSync, writeFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { redactSecrets, SECRET_FILE } = await load("secrets.js")
const { buildReport, hubLog, LogFile, redactDiagnostics, redactReport, tailLog } = await load("report.js")
const { MemoryDatabase } = await load("database.js")
const { MemoryStore } = await load("store.js")
const { MemoryOperations } = await load("operations.js")
const { findExtractionCli } = await load("cli-extraction.js")
const { findOpenCode } = await load("opencode.js")
const { findOllama, preferredExtraction } = await load("defaults.js")

const [, , memory, given] = process.argv
const { texts, home, files, problems, rows, events, lines, filled, calls, computers = [] } = JSON.parse(readFileSync(given, "utf8"))
const answer = {
  secrets: texts.map((text) => redactSecrets(text)), diagnostics: texts.map((text) => redactDiagnostics(text)), reports: texts.map((text) => redactReport(text, home)),
  files: files.map((name) => SECRET_FILE.test(name)), problems: problems.map((problem) => buildReport({ ...problem, home })),
  clis: ["claude_code", "codex_cli", "kiro"].map((cli) => findExtractionCli(cli) ?? null),
  computers: computers.map(([folder, env]) => {
    const programs = [...["claude_code", "codex_cli", "kiro"].map((cli) => findExtractionCli(cli, env, folder)), findOpenCode(env, folder), findOllama(env, folder)]
    const [claude_code, codex_cli, kiro, opencode, ollama] = programs
    return [programs.map((path) => path ?? null), preferredExtraction({ claude_code, codex_cli, kiro, opencode, ollama })]
  }),
}
const db = new MemoryDatabase(join(memory, "memory-v1.sqlite"))
await db.migrate()
for (const row of rows) await db.query(row)
const log = hubLog(memory)
for (const [component, event, fields] of events) log.event(component, event, fields)
answer.log = tailLog(log.path, 10_000)
const operations = new MemoryOperations(new MemoryStore(db, memory), {})
answer.calls = []
for (const input of calls) answer.calls.push(await operations.call("diagnostic_report", input, "user").catch((error) => ({ refused: [error.statusCode ?? 500, error.message] })))

const folder = join(memory, "rotation")
mkdirSync(folder)
for (const [name, content] of filled) writeFileSync(join(folder, name), content)
const file = new LogFile(join(folder, "core.log"))
for (const [text, count] of lines) for (let n = 0; n < count; n++) file.write(text, "[prefix] ")
answer.sizes = readdirSync(folder).filter((name) => name.includes(".log.") || name.endsWith("core.log")).map((name) => statSync(join(folder, name)).size).sort((a, b) => a - b)
answer.tail = tailLog(file.path, 5).map((line) => line.slice(24))
await db.close()
process.stdout.write(JSON.stringify(answer), () => process.exit(0))
