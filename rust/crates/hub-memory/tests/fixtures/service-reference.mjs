// Asks the service of 1.0.3 for the requests of the JSON of argv[2], each world on its own memory folder. Prints the answers.
import { createRequire } from "node:module"
import { existsSync, readFileSync, readdirSync } from "node:fs"
import { release } from "node:os"
import { pathToFileURL } from "node:url"

const root = process.env.REPOSITORY
const load = (path) => import(pathToFileURL(`${root}/packages/${path}`).href)
const { default: fastify } = await import(pathToFileURL(createRequire(`${root}/packages/core/package.json`).resolve("fastify")).href)
const { registerMemory } = await load("memory/dist/routes.js")
const { MemoryError } = await load("memory/dist/contracts.js")

const session = async (request) => {
  if (request.headers.authorization !== "session") throw new MemoryError(401, "sin sesión")
  return { id: "user" }
}
/** Puts the last copy made, and the folder of the world, in a request. */
const filled = (request, directory, last) => {
  const inside = (text) => JSON.stringify(text).slice(1, -1)
  let text = JSON.stringify(request).replaceAll("DIRECTORY", inside(directory))
  if (last) text = text.replaceAll("LAST_PATH", inside(last.path)).replaceAll("LAST", last.id)
  return JSON.parse(text)
}
const answers = []
/** What a file is sent with. */
const served = ["content-type", "content-disposition", "x-content-type-options", "cache-control"]
/** Models and programs that are what the last step `engines` says, and remember what they were asked. */
const engines = (service, off) => {
  const machine = { says: {}, asked: [] }
  const model = (name) => ({
    status: () => ({ model: name, state: "missing", ...machine.says[name] }),
    installed: () => machine.says[name]?.state === "ready",
    install() {
      machine.asked.push(`install ${name}`)
      if (!["ready", "downloading"].includes(machine.says[name]?.state)) machine.says[name] = { state: "downloading" }
      return this.status()
    },
    async cancelInstall() {
      machine.asked.push(`cancel ${name}`)
      if (machine.says[name]?.state === "downloading") machine.says[name] = { state: "error", error: "Descarga cancelada. Podés reintentar." }
      return this.status()
    },
    async close() {},
  })
  const meanwhile = async () => {
    if (machine.says.meanwhile) await (await service.get()).db.query(machine.says.meanwhile)
  }
  const status = async (name) => {
    machine.asked.push(`status ${name}`)
    await meanwhile()
    return machine.says[name] ?? { installed: false, models: [], detail: `Falta ${name}` }
  }
  const test = async (name, model, effort) => {
    machine.asked.push(`test ${name} ${model} ${effort}`)
    const { refused } = machine.says
    if (refused) throw new MemoryError(refused.status, refused.detail)
    return { ok: true, model }
  }
  service.moduleEnabled = (id) => !off.includes(id)
  service.nativeEmbeddings = model("embeddings")
  service.media = { ...Object.fromEntries(["ocr", "decoder", "vision", "audio", "speech"].map((name) => [name, model(name)])), async close() {} }
  service.openCode = { status: () => status("opencode"), test: (name, _signal, effort) => test("opencode", name, effort), async close() {} }
  service.cliExtraction = { status, test: (cli, name, _signal, effort) => test(cli, name, effort), async close() {} }
  service.defaults.detect = () => machine.says.preferred ?? "deepseek"
  globalThis.fetch = async (url) => {
    machine.asked.push(`ollama ${url.replace("/api/tags", "")}`)
    if (!machine.says.ollama) throw new Error("no answer")
    return Response.json({ models: machine.says.ollama.map(({ name, family }) => ({ name, details: { family } })) })
  }
  return machine
}
/** What is not a request. */
const steps = {
  engines: (says, { machine }) => { Object.assign(machine.says, says); return null },
  pause: () => new Promise((resolve) => setTimeout(() => resolve(null), 50)),
  asked: (_, { machine }) => machine.asked.splice(0),
  tick: (_, { service }) => service.defaults.tick().then(() => null, (error) => error.message),
  sql: async (query, { service }) => (await service.get()).db.query(query),
  dump: async (_, { service }) => {
    const { db } = await service.get()
    const dump = {}
    for (const { name } of await db.query("SELECT name FROM sqlite_schema WHERE type='table' AND sql NOT LIKE 'CREATE VIRTUAL%' AND name NOT GLOB '*_fts*' AND name NOT GLOB '*_substrings*' AND name NOT IN ('legacy_import_commits','sqlite_sequence','settings','schema_versions','vector_versions') ORDER BY name")) {
      const columns = (await db.query(`SELECT name,type FROM pragma_table_info('${name}')`)).map(({ name, type }) => (type === "BLOB" ? `hex("${name}") AS "${name}"` : `"${name}"`))
      dump[name] = await db.query(`SELECT ${columns} FROM "${name}" ORDER BY ${columns.map((_, index) => index + 1)}`)
    }
    return dump
  },
  folder: (name, { directory }) => existsSync(`${directory}/${name}`) ? Object.fromEntries(readdirSync(`${directory}/${name}`).sort().map((file) => [file, readFileSync(`${directory}/${name}/${file}`, "utf8")])) : {},
  file: (name, { directory }) => existsSync(`${directory}/${name}`) ? readFileSync(`${directory}/${name}`, "utf8") : null,
}
for (const { directory, requests, off } of JSON.parse(readFileSync(process.argv[2], "utf8"))) {
  const app = fastify({ forceCloseConnections: true })
  app.setErrorHandler((error, _request, reply) => {
    if (!(error instanceof MemoryError)) return reply.code(error.statusCode === 503 ? 503 : 500).send({ detail: error.statusCode === 503 ? error.code : "error interno", ...(error.statusCode === 503 ? { code: error.code } : {}) })
    return reply.code(error.statusCode).send({ detail: error.message, ...(error.code ? { code: error.code } : {}), ...(error.location?.field ? { field: error.location.field } : {}) })
  })
  const { service } = registerMemory(app, { directory, baseUrl: "http://127.0.0.1:1", authorize: session, authorizeUpdate: session, authorizeChatAgent: session, authorizeUsageAgent: session,
    authorizeInstalledAgent: session, worker: false })
  const machine = off && engines(service, off)
  await app.ready()
  const seen = []
  let last
  for (const request of requests) {
    const [step] = Object.keys(steps).filter((name) => name in request)
    if (step) {
      seen.push([200, await steps[step](request[step], { service, machine, directory })])
      continue
    }
    const { method, url, body, nobody } = filled(request, directory, last)
    const response = await app.inject({ method, url, headers: nobody ? {} : { authorization: "session" }, ...(body === undefined ? {} : { payload: body }) })
    const { headers, rawPayload } = response
    const file = response.statusCode === 200 && headers["content-disposition"]
    if (response.statusCode === 204) seen.push([204, null])
    else if (headers["content-type"].startsWith("application/json") && !file) {
      const answer = response.json()
      if (answer?.snapshot_id) last = answer
      seen.push([response.statusCode, answer, ...(headers["cache-control"] ? [headers["cache-control"]] : [])])
    }
    else seen.push([response.statusCode, rawPayload.toString("base64"), served.map((name) => headers[name] ?? null)])
  }
  answers.push(seen)
}
const system = `${process.platform} ${release()} (${process.arch})`
process.stdout.write(JSON.stringify({ answers, system }), () => process.exit(0))
