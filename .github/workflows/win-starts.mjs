// How long 1.0.3 takes to open a program of the fleet, alone and with others.
import { mkdtempSync, mkdirSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join, resolve } from "node:path"
import { pathToFileURL } from "node:url"

const reference = resolve(process.env.AGENTHUB_REFERENCE ?? "..")
const { launchFleet } = await import(pathToFileURL(join(reference, "packages/memory/dist/agents/fleet-launcher.js")).href)
const folder = mkdtempSync(join(tmpdir(), "starts-"))
const script = join(folder, "echo.mjs")
writeFileSync(script, "process.stdin.on('data', data => { console.log('heard ' + data.length); process.exit(0) })")
const kept = ["SystemRoot", "ComSpec", "PATHEXT", "SystemDrive", "windir"]

async function start(name, own) {
  const home = join(folder, name)
  for (const at of ["tmp", "AppData/Local", "AppData/Roaming"]) mkdirSync(join(home, at), { recursive: true })
  const system = join(process.env.SystemRoot, "System32")
  const env = own ? {
    ...Object.fromEntries(kept.map(key => [key, process.env[key]])), PATH: [join(system, "WindowsPowerShell/v1.0"), system].join(";"),
    HOME: home, USERPROFILE: home, APPDATA: join(home, "AppData/Roaming"), LOCALAPPDATA: join(home, "AppData/Local"), TEMP: join(home, "tmp"), TMP: join(home, "tmp"),
  } : process.env
  const began = Date.now()
  const child = launchFleet(process.execPath, [script], { cwd: home, env })
  let told = "", wrong = ""
  child.stdout.on("data", data => { told += data })
  child.stderr.on("data", data => { wrong += data })
  child.stdin.on("error", error => { wrong += error.code })
  child.stdin.write("something\n")
  const code = await new Promise(done => child.once("close", done))
  return `${name}: ${Date.now() - began} ms, ${JSON.stringify(told)}, code ${code} ${wrong.slice(0, 300)}`
}
for (const own of [false, true]) {
  const kind = own ? "own" : "usual"
  console.log(await start(`${kind}-1`, own))
  console.log(await start(`${kind}-2`, own))
  console.log((await Promise.all([0, 1, 2, 3, 4, 5, 6, 7].map(at => start(`${kind}-many-${at}`, own)))).join("\n"))
}
