import { from, NIL } from "../session.mjs"

export default {
  id: "connections",
  async flows(s, ctx) {
    await s.http("jira settings", "GET", "/api/memory/jira-settings", { expect: 200 })
    await s.http("save jira settings", "PUT", "/api/memory/jira-settings", { body: { default_site_url: "https://parity.atlassian.net" } })
    await s.http("read after jira settings", "GET", "/api/memory/jira-settings", { expect: 200 })
    const slack = await s.tool("save connector", "save_connector", { provider: "slack", name: "Parity Slack", config: {}, project_ids: [], enabled: false, interval_minutes: 60 }, { error: false })
    ctx.connector = from(slack, data => data.id)
    await s.tool("read after save", "list_connectors", {}, { error: false })
    const google = await s.operation("save google connector", "save_connector", { provider: "google", name: "Parity Google", config: {}, project_ids: [], enabled: false, interval_minutes: 60 })
    if (google.status === 200) await s.http("google authorization without client", "POST", side => `/api/memory/connectors/${google[side].id}/google/start`, { body: {}, expect: 409 })
    await s.http("save connector credential", "PUT", side => `/api/memory/credentials/${ctx.connector(side)}`, { body: { token: "synthetic-token" } })
    await s.http("google client", "PUT", "/api/memory/credentials/google-client", { body: { client_id: "synthetic-client", client_secret: "synthetic" } })
    await s.tool("google setup status", "google_setup_status", {})
    await s.tool("import google client from missing file", "import_google_client", side => ({ path: `${s.hubs[side].root}/tmp/missing.json` }), { error: true })
    await s.http("google callback without state", "GET", "/api/memory/google/callback?state=unknown&code=unknown", { expect: 400 })
    await s.tool("sync disabled connector", "sync_connector", side => ({ id: ctx.connector(side) }), { error: true })
    await s.tool("sync sources", "sync_sources", {})
    await s.tool("repair unknown", "repair_google", { id: NIL }, { error: true })
    await s.tool("set project Jira key", "update_entity", side => ({ id: ctx.project(side), data: { jira_project_key: "PAR", folders: [`${s.hubs[side].root}/home`] } }), { error: false })
    // Reading issues needs a Jira site, which the sandbox cannot reach.
    await s.tool("sync tasks", "sync_tasks", { source: "agent" }, { error: true })
    const jira = await s.tool("save enabled connector", "save_connector", { provider: "jira", name: "Parity Jira", config: { site_url: "https://parity.atlassian.net", jql: "project = PAR" }, project_ids: [], enabled: true, interval_minutes: 60 })
    // Queues the job; the worker that would reach the site is off.
    await s.tool("sync enabled connector", "sync_connector", side => ({ id: jira[side].id }))
    await s.http("jira server selection", "GET", "/api/automations/jira-server")
    await s.http("save jira server selection", "PUT", "/api/automations/jira-server", { body: { server_id: null } })
    await s.http("validation", "PUT", "/api/memory/jira-settings", { body: { default_site_url: 7 }, expect: [400, 422] })
    await s.tool("tool validation", "save_connector", {}, { error: true })
    await s.http("denied without token", "GET", "/api/memory/jira-settings", { auth: "none", expect: 401 })
  },
  async reads(s) {
    await s.http("jira settings", "GET", "/api/memory/jira-settings", { expect: 200 })
    await s.tool("connectors", "list_connectors", {}, { error: false })
    await s.http("jira server selection", "GET", "/api/automations/jira-server")
  },
  probe: { method: "GET", path: "/api/memory/jira-settings" },
  tool: ["list_connectors", {}],
}
