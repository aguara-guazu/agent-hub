// Asks 1.0.3 for the steps of the JSON of argv[2], each world on its own database. Prints the answers.
import { copyFileSync, readFileSync, readdirSync } from "node:fs"
import { hostname, userInfo } from "node:os"
import { dirname } from "node:path"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/core/dist/${path}`).href)
const { buildApp } = await load("app.js")
const { createAccessToken } = await load("security.js")
const { applyProbeResult } = await load("catalog/reconcile.js")
const { ensureLocalOwner } = await load("local.js")
const { Database } = await load("db/database.js")
const { ProbeRetryScheduler } = await load("catalog/retry.js")
const { OAuthStore } = await import(pathToFileURL(`${process.env.REPOSITORY}/packages/gateway/dist/index.js`).href)
const { MIGRATIONS, runMigrations } = await load("db/migrations.js")

const at = (value, pointer) => pointer.split("/").slice(1).reduce((value, key) => value?.[key], value)
/** Puts what earlier answers saved in the place of `{{name}}`. */
const filled = (value, saved) => JSON.parse(JSON.stringify(value).replaceAll(/\{\{(\w+)\}\}/g, (_, name) => JSON.stringify(saved[name] ?? name).slice(1, -1)))
/** A database of an earlier version, with a copy for the other side. */
const old = (path, { version, rows, copy }) => {
  const later = MIGRATIONS.splice(version)
  const db = new Database(path)
  runMigrations(db, path)
  for (const row of rows) db.run(row)
  db.close()
  MIGRATIONS.push(...later)
  copyFileSync(path, copy)
}
const served = ["content-type", "content-disposition"]
/** What is not a request. */
const steps = {
  sql: (query, { app }) => { app.db.run(query); return null },
  setting: ([name, value], { app }) => { app.store.setSetting(name, value); return null },
  rows: (query, { app }) => app.db.all(query),
  session: async ([name, id], { app, saved }) => { saved[name] = await createAccessToken(app.settings, id); return null },
  probe: ({ server, error, tools }, { app }) => {
    applyProbeResult(app.store, app.store.server(server), { ok: !error, error: error ?? "", tools: tools ?? [] })
    return null
  },
  retry: async (_, { app: { store, settings } }) => {
    await new ProbeRetryScheduler({ store, oauthStore: new OAuthStore(settings.oauthDir), redirectUrl: settings.oauthRedirectUrl }).tick()
    return null
  },
  browser: async (url, { save }) => {
    const answer = await (await fetch(url)).json()
    save(answer)
    return answer
  },
  later: (step, { ask }) => new Promise((resolve) => setTimeout(resolve, 300)).then(() => ask(step)),
  copies: (_, { app }) => readdirSync(dirname(app.settings.databasePath)).filter((name) => name.endsWith(".bak")).length,
}
const answers = []
for (const { settings, saved, asked, before } of JSON.parse(readFileSync(process.argv[2], "utf8"))) {
  if (before) old(settings.databasePath, before)
  const app = buildApp({ ensureOwner: true, settings })
  await app.fastify.ready()
  saved.owner = await createAccessToken(app.settings, ensureLocalOwner(app.store).id)
  const ask = async ([what, body, { as = "owner", save: names = {}, archive, headers: more } = {}]) => {
    const save = (answer) => { for (const [name, pointer] of Object.entries(names)) saved[name] = at(answer, pointer) }
    if (steps[what]) return [200, await steps[what](body, { app, saved, ask, save })]
    const [method, url] = what.split(" ")
    const headers = { ...more, ...(as === null ? {} : { authorization: `Bearer ${saved[as] ?? as}` }) }
    if (archive !== undefined) headers["content-type"] = "application/zip"
    const payload = archive === undefined ? body ?? undefined : Buffer.from(archive, "base64")
    const response = await app.fastify.inject({ method, url, headers, payload })
    const { statusCode, rawPayload } = response
    if (rawPayload.length === 0) return [statusCode, null]
    const files = served.map((name) => response.headers[name] ?? null)
    if (response.headers["content-type"].startsWith("text/html")) return [statusCode, response.payload, files]
    if (!response.headers["content-type"].startsWith("application/json")) return [statusCode, rawPayload.toString("base64"), files]
    const answer = response.json()
    save(answer)
    return [statusCode, answer]
  }
  const seen = []
  for (const step of asked) {
    if (step[0] === "together") seen.push(await Promise.all(step[1].map((step) => ask(filled(step, saved)))))
    else seen.push(await ask(filled(step, saved)))
  }
  answers.push(seen)
  await app.fastify.close()
  app.db.close()
}
const { username } = userInfo()
process.stdout.write(JSON.stringify({ answers, hostname: hostname(), username }), () => process.exit(0))
