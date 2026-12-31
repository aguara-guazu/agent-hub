// A synthetic Notion server with one base of contracts. Records the tool calls in argv[2] and prints its port.
import { appendFileSync } from "node:fs"
import { createServer } from "node:http"

const base = "collection://aaaaaaaa-1111-4111-8111-111111111111"
const page = (number) => `https://www.notion.so/Ficha-${String(number).padStart(8, "0")}111141118111111111111111`
const schema = { Nombre: { type: "title" }, "Área": { type: "multi_select" }, Cliente: { type: "text" }, Inicio: { type: "date" }, Fin: { type: "date" }, "Prórroga": { type: "date" }, "Cierre real": { type: "date" } }
const document = `<data-source url="{{${base}}}">\n<data-source-state>\n${JSON.stringify({ schema })}\n</data-source-state>\n</data-source>`
const row = (number, title, project, start, end) => ({ url: page(number), title, area: JSON.stringify(["DevOps"]), project, start, end, extension: null, closed: null })
const rows = [row(101, "Soporte", "Faro", "2026-09-10", "2027-12-01"), row(102, "Guardia", "faro", "2026-01-01", "2026-09-08"), row(103, "Sin dueño", "Otro", null, null)]

function content(params) {
  if (params.name === "notion-fetch") return { text: document, metadata: { type: "database" }, url: page(900) }
  const from = Number(/OFFSET (\d+)/.exec(params.arguments.data.query)?.[1] ?? 0)
  return { results: rows.slice(from, from + 2), has_more: from + 2 < rows.length }
}

function answer({ method, params }) {
  if (method === "initialize") return { protocolVersion: params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: "fixture", version: "1" } }
  if (method === "tools/list") return { tools: ["notion-fetch", "notion-query-data-sources"].map((name) => ({ name, inputSchema: { type: "object" } })) }
  appendFileSync(process.argv[2], `${JSON.stringify([params.name, params.arguments])}\n`)
  return { content: [{ type: "text", text: JSON.stringify(content(params)) }] }
}

const server = createServer(async (request, response) => {
  let body = ""
  for await (const chunk of request) body += chunk
  if (request.method !== "POST") return response.writeHead(405).end()
  const message = JSON.parse(body)
  if (message.id === undefined) return response.writeHead(202).end()
  response.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify({ jsonrpc: "2.0", id: message.id, result: answer(message) }))
})
server.listen(0, "127.0.0.1", () => process.stdout.write(`${server.address().port}\n`))
