// Stands for claude, codex, kiro-cli and opencode, by the name that it gets first: records how it was started and what it was told, and says what script.json has.
const { readFileSync, writeFileSync, renameSync, statSync } = require("node:fs")
const { join } = require("node:path")

const script = JSON.parse(readFileSync(join(__dirname, "script.json"), "utf8"))
const plain = (text) => text.replace(/[^"'=,[\]]*agenthub-resident-[^/"\\]+/g, "<grant>")
const names = ["PWD", "NO_COLOR", "AGENTHUB_RESIDENT_TURN", "AGENTHUB_OWN", "ORCA_OWN", "CLAUDECODE", "CLAUDE_CODE_EFFORT_LEVEL", "KIRO_API_KEY", "ELECTRON_RUN_AS_NODE", "KEPT", "OPENCODE_CONFIG_CONTENT", "OPENCODE_CONFIG", "OPENCODE_CONFIG_DIR", "AGENTHUB_RESIDENT_TEAM_TOKEN"]
const record = {
  program: process.argv[2],
  args: process.argv.slice(3).map(plain),
  cwd: process.cwd(),
  env: Object.fromEntries(names.map((name) => [name, process.env[name] === undefined ? null : plain(process.env[name])])),
  heard: [],
}
const grant = process.argv.join("\n").match(/[^"'=,[\]\n]*agenthub-resident-[^/"\\]+[/\\]+grant\.json/)
if (grant) record.grant = { content: JSON.parse(readFileSync(grant[0], "utf8")), mode: statSync(grant[0]).mode & 0o777 }
const save = () => {
  writeFileSync(join(__dirname, "record.tmp"), JSON.stringify(record))
  renameSync(join(__dirname, "record.tmp"), join(__dirname, "record.json"))
}
save()

const filled = (text) => text.replace(/<fill:(\d+)>/g, (_, size) => "x".repeat(Number(size)))
const told = (line) => filled(typeof line === "string" ? line : JSON.stringify(line))
const say = (line) => process.stdout.write(`${told(line)}\n`)
const leave = async () => {
  if (script.early) {
    say(script.early)
    await new Promise((resume) => setTimeout(resume, 1500))
  }
  for (const line of script.lines ?? []) say(line)
  if (script.tail) process.stdout.write(told(script.tail))
  if (script.stderr) process.stderr.write(script.stderr)
  if (script.hang) return void setInterval(() => {}, 1000)
  process.exitCode = script.code ?? 0
}

let pending = ""
process.stdin.on("data", (piece) => {
  pending += piece
  if (!script.acp) return
  const lines = pending.split("\n")
  pending = lines.pop()
  for (const line of lines) {
    const message = JSON.parse(line)
    record.heard.push(JSON.parse(plain(line)))
    save()
    const answers = script.acp[message.method ?? `reply ${message.id}`] ?? []
    const own = message.method === "session/set_config_option"
    for (const answer of own ? answers.filter((answer) => answer.method || answer.id === message.id) : answers) say(answer)
  }
})
process.stdin.on("end", () => {
  if (script.acp) return
  record.heard.push(plain(pending))
  save()
  leave()
})
