// A stdio MCP server with the Jira tool names the gateway mirrors, over synthetic issues kept in
// `JIRA_STATE`, so that a gateway started later reads the earlier writes.
import { readFileSync, writeFileSync } from "node:fs"
import { pathToFileURL } from "node:url"

const sdk = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/node_modules/@modelcontextprotocol/sdk/dist/esm/${path}`).href)
const { Server } = await sdk("server/index.js")
const { StdioServerTransport } = await sdk("server/stdio.js")
const { CallToolRequestSchema, ListToolsRequestSchema } = await sdk("types.js")

const issue = (key, summary, status = "To Do") => ({ key, fields: { summary, status: { name: status } } })
const state = process.env.JIRA_STATE
const stored = () => {
  try { return JSON.parse(readFileSync(state, "utf8")) } catch { return [["PAR-1", issue("PAR-1", "First synthetic issue")], ["PAR-2", issue("PAR-2", "Second synthetic issue")]] }
}
const names = ["getJiraIssue", "searchJiraIssuesUsingJql", "editJiraIssue", "createJiraIssue"]

const server = new Server({ name: "jira", version: "1" }, { capabilities: { tools: {} } })
server.setRequestHandler(ListToolsRequestSchema, async () => ({ tools: names.map((name) => ({ name, inputSchema: { type: "object" } })) }))
server.setRequestHandler(CallToolRequestSchema, async ({ params: { name, arguments: args = {} } }) => {
  let answer = {}
  const issues = new Map(stored())
  if (name === "getJiraIssue") answer = issues.get(args.issueIdOrKey)
  if (name === "searchJiraIssuesUsingJql") answer = { issues: [...issues.values()] }
  if (name === "createJiraIssue") {
    issues.set("PAR-3", issue("PAR-3", args.summary))
    answer = { key: "PAR-3" }
  }
  if (name === "editJiraIssue") issues.set(args.issueIdOrKey, issue(args.issueIdOrKey, args.fields.summary, "In Progress"))
  writeFileSync(state, JSON.stringify([...issues]))
  return { content: [{ type: "text", text: JSON.stringify(answer) }] }
})
await server.connect(new StdioServerTransport())
