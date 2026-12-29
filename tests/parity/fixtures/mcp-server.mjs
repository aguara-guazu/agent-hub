import { createInterface } from "node:readline"

const TOOLS = [
  { name: "echo", description: "Returns the given text.", inputSchema: { type: "object", properties: { text: { type: "string" } }, required: ["text"] } },
  { name: "fail", description: "Always reports an error.", inputSchema: { type: "object", properties: {} } },
]

createInterface({ input: process.stdin }).on("line", line => {
  const message = JSON.parse(line)
  if (message.id === undefined) return
  const reply = payload => process.stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id: message.id, ...payload })}\n`)
  if (message.method === "initialize") return reply({ result: { protocolVersion: message.params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: "parity-fixture", version: "1.0.0" } } })
  if (message.method === "tools/list") return reply({ result: { tools: TOOLS } })
  if (message.method === "tools/call") {
    const { name, arguments: input } = message.params
    return reply({ result: { isError: name === "fail", content: [{ type: "text", text: name === "fail" ? "synthetic failure" : String(input?.text ?? "") }] } })
  }
  return reply({ error: { code: -32601, message: "Method not found" } })
})
