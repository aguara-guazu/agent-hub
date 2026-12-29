import { NIL } from "../session.mjs"

export default {
  id: "sharing",
  async flows(s, ctx) {
    // Message expiry is limited to 30 days ahead.
    const expires = new Date(Date.now() + 86_400_000).toISOString()
    const call = (label, body, options) => s.http(label, "POST", "/api/memory/sharing/call", { ...options, body })
    await call("status", { operation: "status" }, { expect: 200 })
    await call("rename", { operation: "rename", name: "Parity Hub" }, { expect: 200 })
    await call("read after rename", { operation: "status" }, { expect: 200 })
    await call("network settings", { operation: "network", settings: { bootstrap: ["127.0.0.1:1"], bind_host: "127.0.0.1" } })
    await call("share project", side => ({ operation: "create", project_id: ctx.project(side) }))
    await call("read after share", { operation: "status" }, { expect: 200 })
    await call("recovery phrase", side => ({ operation: "recovery_phrase", project_id: ctx.project(side) }))
    await call("export", side => ({ operation: "export", project_id: ctx.project(side) }))
    await call("pause", side => ({ operation: "pause", project_id: ctx.project(side), paused: true }))
    await s.tool("shared status", "shared_status", side => ({ project_id: ctx.project(side) }))
    await s.tool("pause shared", "shared_pause", side => ({ project_id: ctx.project(side), paused: true }))
    await s.tool("publish source", "publish_source", side => ({ project_id: ctx.project(side), entity_id: ctx.source(side) }))
    await s.tool("claim work", "claim_work", side => ({ project_id: ctx.project(side), key: "parity" }), { asAgent: true })
    const sent = await s.tool("send message", "send_message", side => ({ project_id: ctx.project(side), text: "parity message", expires_at: expires }), { asAgent: true })
    await s.tool("read messages", "read_messages", side => ({ project_id: ctx.project(side), unread_only: false, limit: 20, offset: 0 }), { asAgent: true })
    if (!sent.failed) await s.tool("ack message", "ack_message", side => ({ project_id: ctx.project(side), message_id: sent[side].event_id ?? sent[side].id, state: "read" }), { asAgent: true })
    await s.tool("shared join with invalid invitation", "shared_join", { invitation: "invalid", folder: "/nonexistent" }, { error: true, asAgent: true })
    await s.tool("shared version unknown", "shared_version", { project_id: NIL, event_id: NIL }, { error: true })
    await s.tool("ack unknown message", "ack_message", { project_id: NIL, message_id: NIL, state: "read" }, { error: true })
    await s.tool("resolve unknown conflict", "resolve_shared", { project_id: NIL, key: "none", event_id: NIL }, { error: true })
    await s.http("orphan channels", "GET", "/api/memory/interhub/orphans")
    const channel = await s.tool("inter-hub create channel", "chat_interhub_create", { name: "parity-channel" }, { asAgent: true })
    if (!channel.failed) {
      const id = side => channel[side].channel?.id ?? channel[side].channel_id ?? channel[side].id
      await s.tool("inter-hub hubs", "chat_interhub_hubs", side => ({ channel_id: id(side) }), { asAgent: true })
      await s.tool("inter-hub code", "chat_interhub_code", side => ({ channel_id: id(side), action: "regenerate" }), { asAgent: true })
      for (const [name, extra] of [["chat_interhub_assign_project", side => ({ project_id: ctx.project(side) })], ["chat_interhub_add_local_agent", () => ({ session_id: "parity-unknown-session" })], ["chat_interhub_remove_local_agent", () => ({ session_id: "parity-unknown-session" })], ["chat_interhub_escalate", () => ({ thread_id: NIL, question_message_id: NIL })], ["chat_interhub_resolve_escalation", () => ({ thread_id: NIL, escalation_id: NIL })]]) {
        await s.tool(name.replace("chat_interhub_", "inter-hub "), name, side => ({ channel_id: id(side), ...extra(side) }), { asAgent: true })
      }
      await s.http("inter-hub roster", "GET", side => `/api/memory/interhub/channels/${id(side)}/roster`)
    }
    await s.tool("inter-hub join invalid code", "chat_interhub_join", { code: "invalid" }, { error: true, asAgent: true })
    await s.http("validation", "POST", "/api/memory/sharing/call", { body: { operation: "rename", name: "" }, expect: [400, 422] })
    await s.http("denied without token", "POST", "/api/memory/sharing/call", { auth: "none", body: { operation: "status" }, expect: 401 })
  },
  async reads(s, ctx) {
    await s.http("status", "POST", "/api/memory/sharing/call", { body: { operation: "status" }, expect: 200 })
    await s.tool("shared status", "shared_status", side => ({ project_id: ctx.project(side) }))
  },
  probe: { method: "POST", path: "/api/memory/sharing/call", body: { operation: "status" } },
}
