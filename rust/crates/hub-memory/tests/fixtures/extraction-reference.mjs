// What 1.0.3 asks a busy provider and what it tells meanwhile, for each case of argv[2]. Prints JSON.
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryAI, TRANSIENT_RETRY_DELAYS_MS } = await load("ai.js")
const { defaultAI } = await load("config.js")
const { MemoryError } = await load("contracts.js")
const { z } = await import(pathToFileURL(`${process.env.REPOSITORY}/node_modules/zod/index.js`).href)

const results = []
for (const { config, busy, broken, stop } of JSON.parse(process.argv[2])) {
  const told = [], cancel = new AbortController()
  let asked = 0
  const fetcher = async () => {
    if (++asked <= busy) return new Response("", { status: 503 })
    if (broken) return new Response("", { status: 400 })
    return Response.json({ message: { content: "{\"a\":1}" }, prompt_eval_count: 3, eval_count: 4, model: "answered" })
  }
  const report = async (value) => {
    if (told.push({ ...value, provider_retry_at: value.provider_retry_at && "later" }) === stop) cancel.abort()
  }
  const ai = new MemoryAI(async () => ({ ...defaultAI, ...config }), {}, fetcher, {}, cancel.signal, report, TRANSIENT_RETRY_DELAYS_MS.map((delay) => delay / 1e4), {}, {})
  let result
  try { result = await ai.extract("Do it.", [1], z.object({ a: z.number() })) }
  catch (error) { result = error instanceof MemoryError ? { refused: [error.statusCode, error.message] } : { stopped: true } }
  results.push({ result, told, asked })
}
process.stdout.write(JSON.stringify({ results, waits: TRANSIENT_RETRY_DELAYS_MS }))
