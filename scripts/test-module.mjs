import { spawnSync } from "node:child_process"
import { dirname, join } from "node:path"
import { fileURLToPath } from "node:url"

/** The tests of each module: the ones of each crate, and the folder of the interface. */
const suites = {
  agents: { "hub-memory": ["chat", "usage"], "hub-core": ["teams", "team_client"], "hub-fleet": ["*"], "hub-daemon": ["chat", "consumption", "protocol", "quota", "session", "tui_detect"] },
  assistants: { "hub-memory": ["assistant*"], "hub-core": ["assistant*"] },
  connections: { "hub-memory": ["connectors"], "hub-core": ["connected"] },
  mcp: { "hub-mcp": ["*"], "hub-gateway": ["*"], "hub-core": ["routes"] },
  memory: { "hub-memory": ["analysis", "archive", "diagnostics", "extraction", "jobs", "registry", "search", "service", "store", "text"], "hub-core": ["cli_host", "engines"] },
  schedules: { "hub-memory": ["schedule*", "decision*", "upcoming"], "hub-core": ["delivery", "effects", "git_push", "jira_guard", "wiring"] },
  sharing: { "hub-memory": ["console", "hostile_peer", "interhub", "publications", "shared_network", "sharing"], "hub-net": ["*"] },
  skills: { "hub-core": ["routes"], "hub-daemon": ["adapters", "inventory", "person_files"] },
  transcriptions: { "hub-memory": ["media", "recording*"], "hub-desktop": ["recordings", "speaker*"], "hub-capture": ["*"], "hub-infer": ["*"] },
}

const [id, ...options] = process.argv.slice(2)
if (!Object.hasOwn(suites, id)) {
  console.error(`Elegí un módulo con npm run test:module -- <id>. Disponibles: ${Object.keys(suites).join(", ")}`)
  process.exit(2)
}
const root = join(dirname(fileURLToPath(import.meta.url)), "..")
const windows = process.platform === "win32"
let failed = false
const run = (command, args, more) => {
  const { error, status } = spawnSync(command, args, { stdio: "inherit", ...more })
  if (error) throw error
  failed ||= status !== 0
}
const cargo = args => run("cargo", ["test", "--no-fail-fast", ...args, "--", ...options], { cwd: join(root, "rust") })
for (const [name, tests] of Object.entries(suites[id])) cargo(["-p", name, ...tests.flatMap(test => ["--test", test])])
run(windows ? "npx.cmd" : "npx", ["vitest", "run", "--passWithNoTests", `src/modules/${id}/`], { cwd: join(root, "frontend"), shell: windows })
process.exitCode = failed ? 1 : 0
