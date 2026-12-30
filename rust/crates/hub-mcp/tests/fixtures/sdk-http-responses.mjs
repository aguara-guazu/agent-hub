// The status, content type and body the stateless 1.0.1 transport answers to each case.
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const sdk = (path) => import(pathToFileURL(join(process.env.REPOSITORY, "node_modules/@modelcontextprotocol/sdk/dist/esm", path)))
const { Server } = await sdk("server/index.js")
const { WebStandardStreamableHTTPServerTransport } = await sdk("server/webStandardStreamableHttp.js")
const { CallToolRequestSchema, ListToolsRequestSchema } = await sdk("types.js")

const answers = []
for (const { method, headers, body } of JSON.parse(process.argv[2])) {
  const server = new Server({ name: "fixture", version: "1" }, { capabilities: { tools: { listChanged: true } }, instructions: "note" })
  server.setRequestHandler(ListToolsRequestSchema, async () => ({ tools: [{ name: "echo", inputSchema: { type: "object" } }] }))
  server.setRequestHandler(CallToolRequestSchema, async (request) => ({ content: [{ type: "text", text: request.params.name }] }))
  const transport = new WebStandardStreamableHTTPServerTransport({ enableJsonResponse: true })
  await server.connect(transport)
  const request = new Request("http://127.0.0.1/mcp", { method, headers })
  const response = await transport.handleRequest(request, body === null ? {} : { parsedBody: typeof body === "string" ? JSON.parse(body) : body })
  const type = response.headers.get("content-type")
  answers.push({ status: response.status, type, body: type === "text/event-stream" ? "" : await response.text() })
  await transport.close()
}
process.stdout.write(JSON.stringify(answers))
process.exit(0)
