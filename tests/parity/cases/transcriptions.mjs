import { NIL } from "../session.mjs"

export default {
  id: "transcriptions",
  async flows(s, ctx) {
    await s.http("media settings", "GET", "/api/memory/media", { expect: 200 })
    await s.http("save media settings", "PUT", "/api/memory/media", { body: { pdf: true }, expect: 200 })
    await s.http("read after save", "GET", "/api/memory/media", { expect: 200 })
    await s.http("cancel module install", "POST", "/api/memory/media/ocr/cancel", { body: {}, expect: [200, 202] })
    await s.http("recording settings", "GET", "/api/memory/recordings/settings", { expect: 200 })
    await s.http("save recording settings", "PUT", "/api/memory/recordings/settings", { body: {} })
    await s.http("read after recording settings", "GET", "/api/memory/recordings/settings", { expect: 200 })
    await s.http("recordings", "GET", "/api/memory/recordings", { expect: 200 })
    await s.http("upcoming meetings", "GET", "/api/memory/recordings/upcoming", { expect: 200 })
    await s.http("voices", "GET", "/api/memory/recordings/voices", { expect: 200 })
    await s.http("recording without files", "POST", "/api/memory/recordings", { body: {}, expect: 422 })
    await s.tool("transcript of a text source", "transcript", side => ({ entity_id: ctx.source(side), limit: 20, offset: 0 }))
    await s.tool("assign unknown fragment", "assign_fragment", side => ({ fragment_id: NIL, project_ids: [ctx.project(side)] }), { error: true })
    await s.tool("process files", "process_files", { force: false })
    await s.http("validation", "PUT", "/api/memory/media", { body: { pdf: "no" }, expect: [400, 422] })
    await s.http("unknown recording audio", "DELETE", `/api/memory/recordings/${NIL}/audio`, { expect: 404 })
    await s.http("denied without token", "GET", "/api/memory/media", { auth: "none", expect: 401 })
  },
  async reads(s) {
    await s.http("media", "GET", "/api/memory/media", { expect: 200 })
    await s.http("recording settings", "GET", "/api/memory/recordings/settings", { expect: 200 })
    await s.http("recordings", "GET", "/api/memory/recordings", { expect: 200 })
  },
  probe: { method: "GET", path: "/api/memory/media" },
  tool: ["process_files", { force: false }],
}
