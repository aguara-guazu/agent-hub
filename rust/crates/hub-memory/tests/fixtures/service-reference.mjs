// Asks the service of 1.0.3 for the requests of the JSON of argv[2], each world on its own memory folder. Prints the answers.
import { createRequire } from "node:module"
import { readFileSync } from "node:fs"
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
const answers = []
/** What a file is sent with. */
const served = ["content-type", "content-disposition", "x-content-type-options", "cache-control"]
for (const { directory, requests } of JSON.parse(readFileSync(process.argv[2], "utf8"))) {
  const app = fastify({ forceCloseConnections: true })
  app.setErrorHandler((error, _request, reply) => {
    if (!(error instanceof MemoryError)) return reply.code(error.statusCode === 503 ? 503 : 500).send({ detail: error.statusCode === 503 ? error.code : "error interno", ...(error.statusCode === 503 ? { code: error.code } : {}) })
    return reply.code(error.statusCode).send({ detail: error.message, ...(error.code ? { code: error.code } : {}), ...(error.location?.field ? { field: error.location.field } : {}) })
  })
  registerMemory(app, { directory, baseUrl: "http://127.0.0.1:1", authorize: session, authorizeUpdate: session, authorizeChatAgent: session, authorizeUsageAgent: session,
    authorizeInstalledAgent: session, worker: false })
  await app.ready()
  const seen = []
  for (const { method, url, body, nobody } of requests) {
    const response = await app.inject({ method, url, headers: nobody ? {} : { authorization: "session" }, ...(body === undefined ? {} : { payload: body }) })
    const { headers, rawPayload } = response
    if (headers["content-type"].startsWith("application/json")) seen.push([response.statusCode, response.json()])
    else seen.push([response.statusCode, rawPayload.toString("base64"), served.map((name) => headers[name] ?? null)])
  }
  answers.push(seen)
}
const system = `${process.platform} ${release()} (${process.arch})`
process.stdout.write(JSON.stringify({ answers, system }), () => process.exit(0))
