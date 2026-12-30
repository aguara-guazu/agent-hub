// A stdio server built on the SDK that 1.0.1 ships, with synthetic tools.
import { pathToFileURL } from "node:url"

const sdk = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/node_modules/@modelcontextprotocol/sdk/dist/esm/${path}`).href)
const { Server } = await sdk("server/index.js")
const { StdioServerTransport } = await sdk("server/stdio.js")
const { CallToolRequestSchema, ListToolsRequestSchema } = await sdk("types.js")

const server = new Server({ name: "fixture", version: "1" }, { capabilities: { tools: {} } })
const inputSchema = { type: "object" }
server.setRequestHandler(ListToolsRequestSchema, async () => ({
  tools: [
    { name: "echo", inputSchema },
    { name: "structured", inputSchema, outputSchema: { type: "object" } },
    { name: "boom", inputSchema },
    { name: "mismatch", inputSchema, outputSchema: { type: "object", required: ["n"] } },
    { name: "tasked", inputSchema, execution: { taskSupport: "required" } },
  ],
}))
server.setRequestHandler(CallToolRequestSchema, async ({ params }) => {
  if (params.name === "boom") throw new Error("boom")
  if (params.name === "mismatch") return { content: [], structuredContent: { other: 1 } }
  return { content: [{ type: "text", text: JSON.stringify(params) }], extra: true }
})
await server.connect(new StdioServerTransport())
