import { unorderedEvidence } from "../lib.mjs"
import { NIL } from "../session.mjs"

/** A 45 s wall-clock timer scans project profiles and writes these fields. */
export const BACKGROUND_FIELDS = ["last_scan", "last_error"]

/** Only the types the timer writes are masked; any other stays literal and differs from the other side. */
const written = value => value === null || typeof value === "string" ? "<background>" : value

export function background(body) {
  if (Array.isArray(body)) return body.map(background)
  if (!body || typeof body !== "object") return body
  return Object.fromEntries(Object.entries(body).map(([key, value]) => {
    if (BACKGROUND_FIELDS.includes(key)) return [key, written(value)]
    if (key === "model" && value && "gap" in value) return [key, { ...background(value), gap: "<background>", projects: "<background>" }]
    return [key, background(value)]
  }))
}

export default {
  id: "assistants",
  async flows(s, ctx) {
    const get = (label, path) => s.http(label, "GET", path, { mask: background })
    const settings = await s.http("settings", "GET", "/api/assistants/settings", { expect: 200 })
    await s.http("save settings", "PUT", "/api/assistants/settings", { body: side => ({ version: settings[side].version ?? 0, config: settings[side].config ?? {} }) })
    await s.http("read after settings", "GET", "/api/assistants/settings", { expect: 200 })
    await s.http("overview", "GET", "/api/assistants/chat", { expect: 200, mask: body => unorderedEvidence(background(body)) })
    await s.http("chat without provider", "POST", "/api/assistants/chat", { body: { text: "parity synthetic request" }, mask: unorderedEvidence })
    await s.http("projects", "GET", "/api/assistants/projects", { expect: 200, mask: background })
    const route = suffix => side => `/api/assistants/projects/${ctx.project(side)}${suffix}`
    // An active profile is scanned by a 45 s background timer, which would make its state depend on the clock.
    const profile = await get("project profile", route(""))
    await s.http("save project profile", "PUT", route(""), { body: side => ({ version: profile[side].version ?? 0, config: { ...(profile[side].config ?? profile[side].profile), active: false } }), expect: 200, mask: background })
    await get("read after profile", route(""))
    await get("project chat", route("/chat"))
    await s.http("scan", "POST", "/api/assistants/scan", { body: {}, mask: background })
    await get("work", "/api/assistants/work")
    await get("project work", side => `/api/assistants/work/${ctx.project(side)}`)
    await get("inbox", "/api/assistants/inbox")
    await s.http("notices", "GET", "/api/assistants/notices")
    await s.http("claim notices", "POST", "/api/assistants/notices/claim", { body: { consumer: "00000000-0000-4000-8000-000000000002" } })
    await s.http("dismiss unknown case", "POST", "/api/assistants/cases/dismiss", { body: { ids: [NIL] } })
    await s.http("unknown case", "GET", `/api/assistants/cases/${NIL}`, { expect: 404 })
    await s.http("validation", "PUT", "/api/assistants/settings", { body: { version: -1 }, expect: [400, 422] })
    await s.http("denied without token", "GET", "/api/assistants/settings", { auth: "none", expect: 401 })
  },
  async reads(s, ctx) {
    await s.http("settings", "GET", "/api/assistants/settings", { expect: 200 })
    await s.http("projects", "GET", "/api/assistants/projects", { expect: 200, mask: background })
    await s.http("project profile", "GET", side => `/api/assistants/projects/${ctx.project(side)}`, { mask: background })
  },
  probe: { method: "GET", path: "/api/assistants/settings" },
}
