// Runs the steps of argv[3] with the engines of 1.0.3 over the folder of argv[2], with programs
// that stand in for the ones of the person. Prints what each step answered.
import { existsSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs"
import { homedir } from "node:os"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const [, , folder, steps] = process.argv
const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { CliExtractionRuntime, findExtractionCli } = await load("cli-extraction.js")
const { OpenCodeRuntime } = await load("opencode.js")
const { TeamCatalog } = await load("agents/team-catalog.js")
const { MemoryAI } = await load("ai.js")
const { MemoryError } = await load("contracts.js")
const { Vault, defaultAI } = await load("config.js")
const { z } = await import(pathToFileURL(`${process.env.REPOSITORY}/node_modules/zod/index.js`).href)

// What stands in for the programs is only reached through this home and this PATH.
if (!homedir().startsWith(folder)) throw new Error("the home is not the one of the test")
for (const cli of ["claude_code", "codex_cli", "kiro"]) {
  if (!findExtractionCli(cli)?.startsWith(folder)) throw new Error(`${cli} is not the one of the test`)
}

let ahead = 0
const Real = Date
globalThis.Date = class extends Real {
  constructor(...given) {
    if (given.length) super(...given)
    else super(Real.now() + ahead)
  }
  static now() { return Real.now() + ahead }
}

const memory = join(folder, "memory")
const told = []
const keys = {}
const claudeSession = (state) => told.push({ session: state })
const kiroApiKey = () => keys.kiro
const runtime = new CliExtractionRuntime(memory, { claudeSession, kiroApiKey })
const hurried = new CliExtractionRuntime(memory, { claudeSession, kiroApiKey, requestMs: 1500 })
const openCode = new OpenCodeRuntime(memory)
const slowOpenCode = new OpenCodeRuntime(memory, { startupMs: 1500 })
const catalog = new TeamCatalog(runtime)
const vault = new Vault(memory)

let answers = []
const web = async (url, init) => {
  told.push({ url, method: init.method ?? "GET", headers: init.headers ?? {}, body: init.body === undefined ? null : JSON.parse(init.body) })
  const next = answers.shift()
  if (!next) throw new TypeError("fetch failed")
  return new Response(next.raw ?? JSON.stringify(next.body), { status: next.status ?? 200 })
}
const EVIDENCE = z.toJSONSchema(z.object({ code: z.string() }))

async function run([what, ...given]) {
  if (what === "script") return void writeFileSync(join(folder, "script.json"), JSON.stringify(given[0]))
  const file = given[0] + (process.platform === "win32" ? ".exe" : "")
  if (what === "away") return void renameSync(join(folder, "bin", file), join(folder, file))
  if (what === "back") return void renameSync(join(folder, file), join(folder, "bin", file))
  if (what === "key") return void (keys[given[0]] = given[1])
  if (what === "ahead") return void (ahead += given[0])
  if (what === "status") return await runtime.status(given[0])
  if (what === "fleet") return await runtime.fleetStatus(given[0])
  if (what === "test") return await runtime.test(given[0], given[1], undefined, given[2])
  if (what === "extract") return await runtime.extract(given[0], given[1], "Read.", { text: "ñandú" }, given[3] ?? EVIDENCE, undefined, given[2])
  if (what === "late") return await hurried.extract(given[0], given[1], "Read.", { text: "ñandú" }, EVIDENCE)
  if (what === "together") return await Promise.all(given[3].map((n) => runtime.extract(given[0], given[1], "Read.", { n }, EVIDENCE, undefined, given[2])))
  if (what === "catalog") return await catalog.catalog()
  if (what === "choose") return await catalog.validate(...given)
  if (what === "open status") return await openCode.status()
  if (what === "open silent") return await slowOpenCode.status()
  if (what === "open test") return await openCode.test(given[0], undefined, given[1])
  if (what === "open extract") return await openCode.extract(given[0], "Read.", { text: "ñandú" }, given[2] ?? EVIDENCE, undefined, given[1])
  if (what === "open rest") return void (await new Promise((resolve) => setTimeout(resolve, given[0])))
  if (what === "open close") return void (await openCode.close())
  if (what === "cut" || what === "open cut") {
    const controller = new AbortController()
    const asked = what === "cut"
      ? runtime.extract(given[0], given[1], "Read.", { text: "ñandú" }, EVIDENCE, controller.signal)
      : openCode.extract(given[0], "Read.", { text: "ñandú" }, EVIDENCE, controller.signal)
    asked.catch(() => undefined)
    while (!existsSync(join(folder, "record.jsonl")) || !readFileSync(join(folder, "record.jsonl"), "utf8").includes(given.at(-1))) await new Promise((resolve) => setTimeout(resolve, 20))
    controller.abort()
    return await asked
  }
  if (what === "web") {
    const [config, replies, key] = given
    answers = replies
    vault.delete("deepseek")
    if (key) vault.save("deepseek", { api_key: key })
    const settings = { ...defaultAI, remote_processing_enabled: true, embeddings_enabled: true, ...config }
    const ai = new MemoryAI(async () => settings, vault, web, openCode, undefined, undefined, [], runtime)
    if (config.embedding_model) return await ai.embed(["uno", "dos"])
    return await ai.extract("Read.", { text: "ñandú" }, z.object({ code: z.string() }), (raw) => raw)
  }
  throw new Error(`unknown step ${what}`)
}

const results = []
for (const step of JSON.parse(readFileSync(steps, "utf8"))) {
  let answer
  try {
    answer = { ok: (await run(step)) ?? null }
  } catch (error) {
    if (error instanceof MemoryError) answer = { status: error.statusCode, message: error.message, code: error.code ?? null, transient: error.transient === true }
    else answer = { other: error?.name === "AbortError" ? "cut" : "unknown" }
  }
  const record = join(folder, "record.jsonl")
  if (existsSync(record)) {
    const lines = readFileSync(record, "utf8").trim().split("\n").map((line) => JSON.parse(line))
    told.push(...lines)
    rmSync(record)
  }
  results.push({ answer, told: told.splice(0) })
}
await runtime.close()
await openCode.close()
await slowOpenCode.close()
await new Promise((resolve) => process.stdout.write(JSON.stringify(results), resolve))
process.exit(0)
