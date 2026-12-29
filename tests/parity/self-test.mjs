/* global fetch */
import assert from "node:assert/strict"
import { once } from "node:events"
import { createServer } from "node:http"
import { normalizeResponse, compareResponses, startMutationProxy } from "./lib.mjs"

const upstream = createServer((request, response) => {
  const payload = { id: "11111111-1111-4111-8111-111111111111", created_at: "2026-12-29T00:00:00.000Z", items: [{ name: "first" }, { name: "second" }], message: "original" }
  response.writeHead(201, { "content-type": "application/json" })
  response.end(JSON.stringify(payload))
})
await new Promise(resolve => upstream.listen(0, "127.0.0.1", resolve))
const upstreamAddress = upstream.address()
const upstreamPort = typeof upstreamAddress === "object" && upstreamAddress ? upstreamAddress.port : 0

const baseline = { status: 201, headers: { "content-type": "application/json" }, body: { id: "11111111-1111-4111-8111-111111111111", agent_label: "33333333-3333-4333-8333-333333333333", created_at: "2026-12-29T00:00:00.000Z", items: [{ name: "first" }, { name: "second" }], message: "original" } }
const equivalent = { status: 201, headers: { "content-type": "application/json" }, body: { id: "22222222-2222-4222-8222-222222222222", agent_label: "44444444-4444-4444-8444-444444444444", created_at: "2026-12-30T01:02:03.000Z", items: [{ name: "first" }, { name: "second" }], message: "original" } }
assert.deepEqual(normalizeResponse(baseline), normalizeResponse(equivalent))

for (const mutation of ["missing-field", "status", "error-text", "array-order"]) {
  const proxy = await startMutationProxy({ upstream: `http://127.0.0.1:${upstreamPort}`, mutation })
  try {
    const response = await fetch(proxy.url + "/probe")
    const body = await response.json()
    assert.throws(() => compareResponses(baseline, { status: response.status, headers: { "content-type": response.headers.get("content-type") ?? "" }, body }), /parity mismatch/, mutation)
  } finally {
    proxy.close()
  }
}

upstream.close()
await once(upstream, "close")
console.log("parity self-test passed")
