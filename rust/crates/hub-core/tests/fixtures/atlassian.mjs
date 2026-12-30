// A synthetic Atlassian server: what it answers depends on the path. Prints its port.
import { createServer } from "node:http"

const site = (name, more = {}) => ({ id: `${name}-cloud`, name, url: `https://${name}.atlassian.net`, scopes: ["read:jira-work"], ...more })
/** Of the project that is asked for, with what was asked in its title. */
let asked = {}
const key = () => /project = "(.*?)"/.exec(asked.jql)?.[1] ?? "OTRO"
const issue = number => ({ id: String(10000 + number), key: `${key()}-${number}`, fields: { summary: `Tarea ${number} ${JSON.stringify(asked)}`, description: null,
  status: { name: "En curso", statusCategory: { key: "indeterminate" } }, issuetype: { name: "Tarea" }, priority: { name: "Alta" }, assignee: null,
  duedate: "2026-03-04", updated: "2026-01-02T10:00:00.000-0300", project: { key: key(), name: "Faro" }, issuelinks: [] } })
const many = (from, count) => Array.from({ length: count }, (_, index) => issue(from + index))
const failed = value => ({ failed: value })

/** What each path answers when it is asked for the sites; without one, the site of the project. */
const sites = {
  "two-sites": [site("acme"), site("otra")],
  "same-site-twice": [site("acme"), site("acme", { id: "again" })],
  "no-sites": [],
  "other-site": [site("otra")],
  "no-scope": [site("acme", { scopes: ["read:confluence"] })],
  "no-scopes": [site("acme", { scopes: undefined })],
  "strange-sites": [site("acme", { url: "http://acme.atlassian.net" }), site("acme", { url: "https://acme.atlassian.net.example" }), site("acme", { id: 4 }), site("acme", { url: "no" })],
  "sites-not-a-list": { sites: [] },
  "sites-denied": failed(JSON.stringify({ statusCode: 401, message: "no" })),
  "sites-broken": failed("Se rompió"),
}
const pages = {
  "pages": next => next === "b" ? { issues: many(3, 1), isLast: true } : next === "a" ? { issues: many(2, 1), nextPageToken: "b" } : { issues: many(1, 1), isLast: false, nextPageToken: "a" },
  "empty": () => ({ issues: [], isLast: true }),
  "full-without-cursor": () => ({ issues: many(1, 100) }),
  "small-page-full": () => ({ issues: many(1, 2), maxResults: 2 }),
  "total-reached": () => ({ issues: many(1, 2), total: 2 }),
  "total-missing": () => ({ issues: many(1, 2), total: 7 }),
  "null-total": () => ({ issues: many(1, 100), total: null }),
  "no-cursor": () => ({ issues: [], isLast: false }),
  "contradictory": () => ({ issues: [], isLast: true, nextPageToken: "a" }),
  "repeated": () => ({ issues: [], nextPageToken: "a" }),
  "strange-cursor": () => ({ issues: [], nextPageToken: 5 }),
  "warned": () => ({ issues: [], isLast: true, warningMessages: ["No se ve el proyecto"] }),
  "no-warnings": () => ({ issues: [], isLast: true, warningMessages: [], errorMessages: [] }),
  "not-issues": () => ({ message: "otra cosa" }),
  "denied-code": () => failed(JSON.stringify({ statusCode: 403, message: "x" })),
  "denied-status": () => failed(JSON.stringify({ status: "401" })),
  "denied-text": () => failed("Request failed: HTTP  403"),
  "denied-word": () => failed("Unauthorized; scope does not match"),
  "similar-word": () => failed("unauthorizedly HTTP 4031"),
  "failed": () => failed("Se rompió"),
  "not-json": () => "hola",
  "structured": () => ({ structured: { issues: many(1, 1), isLast: true } }),
}

function content(value) {
  if (value?.failed !== undefined) return { isError: true, content: [{ type: "text", text: value.failed }] }
  if (value?.structured) return { content: [{ type: "text", text: "ver structuredContent" }], structuredContent: value.structured }
  return { content: [{ type: "text", text: typeof value === "string" ? value : JSON.stringify(value) }] }
}

function answer({ method, params }, mode) {
  if (method === "initialize") return { protocolVersion: params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: "fixture", version: "1" } }
  const names = mode === "one-tool" ? ["searchJiraIssuesUsingJql"] : ["searchJiraIssuesUsingJql", "getAccessibleAtlassianResources"]
  if (method === "tools/list") return { tools: names.map(name => ({ name, inputSchema: { type: "object" } })) }
  if (params.name === names[1]) return content(sites[mode] ?? [site("acme")])
  asked = params.arguments
  return content((pages[mode] ?? pages.pages)(asked.nextPageToken))
}

const server = createServer(async (request, response) => {
  let body = ""
  for await (const chunk of request) body += chunk
  if (request.method !== "POST") return response.writeHead(405).end()
  const message = JSON.parse(body)
  if (message.id === undefined) return response.writeHead(202).end()
  const reply = { jsonrpc: "2.0", id: message.id, result: answer(message, request.url.slice(1)) }
  response.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify(reply))
})
server.listen(0, "127.0.0.1", () => process.stdout.write(`${server.address().port}\n`))
