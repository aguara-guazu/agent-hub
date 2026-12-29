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
    await s.http("orphan channels", "GET", "/api/memory/interhub/orphans")
    const agent = { asAgent: true }
    // Inter-hub channels need the project shared and active, so they run before it is paused.
    const channel = await s.tool("inter-hub create channel", "chat_interhub_create", side => ({ name: "parity-channel", project_id: ctx.project(side) }), agent)
    const id = side => channel[side]?.channel?.id ?? channel[side]?.channel_id ?? channel[side]?.id
    await s.tool("inter-hub hubs", "chat_interhub_hubs", side => ({ channel_id: id(side) }), agent)
    await s.tool("inter-hub code", "chat_interhub_code", side => ({ channel_id: id(side), action: "regenerate" }), agent)
    await s.http("inter-hub roster", "GET", side => `/api/memory/interhub/channels/${id(side)}/roster?project_id=${ctx.project(side)}`, { expect: 200 })

    // A second session in the leader's channel: only an agent of the same project can be added.
    const helper = { ...agent, conversation: 4 }
    const joined = await s.tool("join chat as helper", "chat_join", side => ({ path: `${s.hubs[side].root}/home` }), helper)
    const own = side => ({ session_key: joined[side].session_key })
    const named = await s.tool("set nickname as helper", "chat_set_nick", side => ({ ...own(side), nickname: "parity-helper" }), helper)
    const helperId = side => named[side]?.session?.id ?? NIL
    await s.tool("inter-hub add_local_agent", "chat_interhub_add_local_agent", side => ({ channel_id: id(side), session_id: helperId(side) }), agent)
    await s.tool("inter-hub remove_local_agent", "chat_interhub_remove_local_agent", side => ({ channel_id: id(side), session_id: helperId(side) }), agent)

    const mine = side => ({ session_key: ctx.session(side) })
    const question = await s.tool("question in the inter-hub channel", "chat_send", side => ({ ...mine(side), channel_id: id(side), title: "Parity question", text: "synthetic question", kind: "question", mentions: [], request_id: "parity-question-1" }), agent)
    // An escalation is accepted only after five minutes without an answer.
    await s.tool("inter-hub escalate", "chat_interhub_escalate", side => ({ channel_id: id(side), thread_id: question[side]?.thread_id ?? NIL, question_message_id: question[side]?.id ?? NIL }), { ...agent, error: true })
    await s.tool("inter-hub resolve_escalation", "chat_interhub_resolve_escalation", side => ({ channel_id: id(side), thread_id: question[side]?.thread_id ?? NIL, escalation_id: NIL }), { ...agent, error: true })
    // A channel stays without project only when its creator has none of its own and two shared projects are candidates.
    const second = await s.tool("create second project", "create_entity", { kind: "project", allow_duplicate: false, title: "Parity second project", data: {}, project_ids: [] })
    await call("share second project", side => ({ operation: "create", project_id: second[side]?.id }))
    // The Hub takes the workspace, and so the project, from the session's working folder.
    const outsider = { ...agent, conversation: 5, folder: "tmp" }
    const outside = await s.tool("join chat without project", "chat_join", side => ({ path: `${s.hubs[side].root}/tmp` }), outsider)
    const alone = side => ({ session_key: outside[side].session_key })
    await s.tool("set nickname without project", "chat_set_nick", side => ({ ...alone(side), nickname: "parity-outsider" }), outsider)
    const loose = await s.tool("create inter-hub channel without project", "chat_interhub_create", side => ({ ...alone(side), name: "parity-loose" }), outsider)
    const looseId = side => loose[side]?.channel?.id ?? loose[side]?.channel_id ?? loose[side]?.id
    await s.tool("inter-hub assign_project", "chat_interhub_assign_project", side => ({ ...alone(side), channel_id: looseId(side), project_id: ctx.project(side) }), outsider)
    await s.http("person deletes the second inter-hub channel", "POST", "/api/memory/chat/channels/delete", { body: side => ({ channel_id: looseId(side), reason: "parity" }), expect: 200 })
    await call("pause", side => ({ operation: "pause", project_id: ctx.project(side), paused: true }))
    // Both shared projects end paused: the running-network count in the status is not stored.
    await call("pause second", side => ({ operation: "pause", project_id: second[side]?.id, paused: true }))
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
