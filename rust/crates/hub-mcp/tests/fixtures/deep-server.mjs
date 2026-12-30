// A server whose tool results nest as deep as the tool name says, over stdio or HTTP.
import { createServer } from "node:http"
import { createInterface } from "node:readline"

// The whole message has `depth` levels: two belong to the envelope and the result.
const nested = (depth) => `${"[".repeat(depth - 3)}1${"]".repeat(depth - 3)}`

function answer(message) {
  const { id, method, params } = message
  if (id === undefined) return null
  const reply = (result) => `{"jsonrpc":"2.0","id":${JSON.stringify(id)},"result":${result}}`
  if (method === "initialize") {
    return reply(JSON.stringify({ protocolVersion: params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: "deep", version: "1" } }))
  }
  if (method === "tools/call") return reply(`{"content":[],"structuredContent":{"value":${nested(Number(params.name))}}}`)
  return reply("{}")
}

if (process.argv[2] === "stdio") {
  for await (const line of createInterface({ input: process.stdin })) {
    const text = answer(JSON.parse(line))
    if (text) process.stdout.write(`${text}\n`)
  }
} else {
  const server = createServer(async (request, response) => {
    let body = ""
    for await (const chunk of request) body += chunk
    if (request.method !== "POST") return response.writeHead(405).end()
    const text = answer(JSON.parse(body))
    if (!text) return response.writeHead(202).end()
    response.writeHead(200, { "content-type": "application/json" }).end(text)
  })
  server.listen(0, "127.0.0.1", () => process.stdout.write(`${server.address().port}\n`))
  process.stdin.on("end", () => process.exit(0)).resume()
}
