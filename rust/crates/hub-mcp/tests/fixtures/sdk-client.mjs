// The SDK client of 1.0.1 over stdio. Prints what it observed to stderr as one JSON line.
import { pathToFileURL } from "node:url"

const sdk = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/node_modules/@modelcontextprotocol/sdk/dist/esm/${path}`).href)
const { Client } = await sdk("client/index.js")
// The server transport is a plain stdin/stdout framing, usable from either side.
const { StdioServerTransport } = await sdk("server/stdio.js")
const { ListRootsRequestSchema, ToolListChangedNotificationSchema } = await sdk("types.js")

const client = new Client({ name: "probe", version: "1" }, { capabilities: { roots: {} } })
client.setRequestHandler(ListRootsRequestSchema, async () => ({ roots: [{ uri: "file:///synthetic" }] }))
let changed
const notified = new Promise((resolve) => { changed = resolve })
client.setNotificationHandler(ToolListChangedNotificationSchema, () => changed(true))
await client.connect(new StdioServerTransport())
const tools = await client.listTools()
const called = await client.callTool({ name: "echo", arguments: { b: 1, a: "x" } })
const unknown = await client.ping().then(() => client.listPrompts()).then(() => null, (error) => error.message)
const seen = {
  version: client.getServerVersion(),
  capabilities: client.getServerCapabilities(),
  instructions: client.getInstructions(),
  tools: tools.tools,
  called,
  unknown,
  notified: await notified,
}
process.stderr.write(`${JSON.stringify(seen)}\n`)
process.exit(0)
