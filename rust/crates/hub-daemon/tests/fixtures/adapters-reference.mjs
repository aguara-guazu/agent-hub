// Runs one scenario with the adapters of 1.0.2 and prints what each step did and left on disk.
// The scenario comes on stdin: {home, kind, steps}. A step either plans and applies a snapshot or
// changes a file as the person would.
import { lstatSync, mkdirSync, readdirSync, readFileSync, readlinkSync, rmSync, writeFileSync } from "node:fs"
import { dirname, join } from "node:path"
import { pathToFileURL } from "node:url"

const dist = (file) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/daemon/dist/adapters/${file}`).href)
const A = await dist("index.js")
const { planMemoryHooks, hookCommand } = await dist("memory-hooks.js")
const { planUsageStatusline } = await dist("usage-statusline.js")

let input = ""
for await (const chunk of process.stdin) input += chunk
const { home, kind, steps, commands, account } = JSON.parse(input)

function tree(root) {
  const found = {}
  const walk = (dir, prefix) => {
    for (const name of readdirSync(dir).sort()) {
      const path = join(dir, name)
      const info = lstatSync(path)
      if (info.isSymbolicLink()) found[prefix + name] = { link: readlinkSync(path) }
      else if (info.isDirectory()) walk(path, `${prefix}${name}/`)
      else found[prefix + name] = { mode: info.mode & 0o777, text: readFileSync(path, "utf-8") }
    }
  }
  walk(root, "")
  return found
}

const results = []
if (commands) {
  // The commands of Windows, as the module computes them there.
  Object.defineProperty(process, "platform", { value: "win32" })
  const windows = await import(pathToFileURL(`${process.env.REPOSITORY}/packages/daemon/dist/adapters/memory-hooks.js`).href + "?windows")
  for (const { command, args, encoded } of commands) {
    try {
      results.push({ command: windows.hookCommand(command, args, encoded) })
    } catch (error) {
      results.push({ error: error.message })
    }
  }
} else if (account) {
  const desktop = new A.ClaudeDesktopAdapter()
  results.push(desktop.readAccountSkills(account, home, "T"), desktop.accountCacheStamp(home))
} else {
  const adapter = A.adapterFor(kind)
  for (const step of steps) {
    if (step.write) {
      const path = join(home, step.write)
      mkdirSync(dirname(path), { recursive: true })
      writeFileSync(path, step.text, { mode: 0o600 })
      continue
    }
    if (step.remove) {
      rmSync(join(home, step.remove), { recursive: true, force: true })
      continue
    }
    const endpoint = A.gatewayEndpoint(step.endpoint)
    const context = { geminiEndpoints: (step.gemini ?? []).map((item) => A.gatewayEndpoint(item)) }
    const outcome = { written: [], removed: [], adopted: [], skipped: [], drift: [] }
    const run = (plan) => {
      const [changes, drift] = plan
      const applied = A.applyChanges(changes)
      for (const key of ["written", "removed", "adopted", "skipped"]) outcome[key].push(...applied[key])
      outcome.drift.push(...[...drift, ...applied.drift].map(A.describeDrift))
    }
    run(adapter.planDetailed(step.snapshot, endpoint, home, context))
    run(planMemoryHooks(step.snapshot, endpoint, home))
    run(planUsageStatusline(step.snapshot, endpoint, home))
    outcome.read = adapter.readDrift(home).items.map(A.describeDrift)
    outcome.tree = tree(home)
    results.push(outcome)
  }
}
process.stdout.write(JSON.stringify(results), () => process.exit(0))
