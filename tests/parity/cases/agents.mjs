import { from, NIL } from "../session.mjs"

export default {
  id: "agents",
  async flows(s, ctx) {
    const enrolled = await s.http("enroll machine", "POST", "/api/machines/enroll", { body: { hostname: "parity-machine", os: "test", daemon_version: "1.0.1" }, expect: 200 })
    for (const side of ["left", "right"]) s.hubs[side].daemonToken = enrolled[side].token
    ctx.machine = from(enrolled, data => data.machine.id)
    const registered = await s.http("register agents", "POST", side => `/api/machines/${ctx.machine(side)}/agents`, { auth: "daemon", body: { agents: [{ cli_kind: "claude_code", cli_version: "1.0.0", config_path: "/parity/claude.json" }, { cli_kind: "codex_cli", cli_version: "1.0.0", config_path: "/parity/codex.toml" }] }, expect: 200 })
    const list = data => Array.isArray(data) ? data : data.agents
    ctx.agent = side => list(registered[side])[0].id
    s.agentId = ctx.agent
    const agent = { asAgent: true }
    await s.http("read after enroll", "GET", "/api/machines", { expect: 200 })
    await s.http("disable agent", "PATCH", side => `/api/machines/agents/${ctx.agent(side)}`, { body: { enabled: false }, expect: 200 })
    await s.http("read after disable", "GET", "/api/machines", { expect: 200 })
    await s.http("enable agent", "PATCH", side => `/api/machines/agents/${ctx.agent(side)}`, { body: { enabled: true }, expect: 200 })
    await s.http("collaboration", "GET", "/api/collaboration", { expect: 200 })
    await s.http("save collaboration", "PUT", "/api/collaboration", { body: { enabled: true } })
    await s.http("read after collaboration", "GET", "/api/collaboration", { expect: 200 })
    await s.http("team preferences", "GET", "/api/memory/teams/preferences")
    await s.http("save team preferences", "PUT", "/api/memory/teams/preferences", { body: {} })
    const joined = await s.tool("join chat", "chat_join", side => ({ path: `${s.hubs[side].root}/home` }), agent)
    if (!joined.failed) {
      const key = side => joined[side].session_key
      await s.tool("set nickname", "chat_set_nick", side => ({ session_key: key(side), nickname: "parity-bot" }), agent)
      const channel = await s.tool("create channel", "chat_create_channel", side => ({ session_key: key(side), name: "parity", description: "synthetic" }), agent)
      await s.tool("read after create", "chat_channels", { limit: 20, offset: 0 }, agent)
      const message = await s.tool("send message", "chat_send", side => ({ session_key: key(side), channel_id: channel[side]?.channel?.id ?? channel[side]?.id, title: "Parity thread", text: "synthetic message", mentions: [], request_id: "parity-message-1" }), agent)
      const thread = side => message[side]?.thread_id
      if (thread("left")) {
        await s.tool("read thread", "chat_read", side => ({ session_key: key(side), thread_id: thread(side), unread_only: false, limit: 20, offset: 0 }), agent)
        await s.tool("record work", "chat_work_update", side => ({ session_key: key(side), thread_id: thread(side), work_id: "parity", request_id: "parity-work-1", expected_version: 0, event: "started", summary: "started" }), agent)
        await s.tool("work list", "chat_work_list", side => ({ session_key: key(side), thread_id: thread(side), limit: 20, offset: 0 }), agent)
        await s.tool("resolve thread", "chat_resolve", side => ({ session_key: key(side), thread_id: thread(side), state: "resolved" }), agent)
      }
      await s.tool("threads", "chat_threads", side => ({ session_key: key(side), limit: 20, offset: 0 }), agent)
      await s.tool("inbox", "chat_inbox", side => ({ session_key: key(side), unread_only: false, limit: 20, offset: 0 }), agent)
      await s.tool("own usage", "usage_self", side => ({ session_key: key(side) }), agent)
      await s.tool("team usage", "usage_team", side => ({ session_key: key(side) }), agent)
      const channelId = side => channel[side]?.channel?.id ?? channel[side]?.id
      const session = (side, extra = {}) => ({ session_key: key(side), ...extra })
      await s.tool("resolve target", "chat_resolve_target", side => session(side), agent)
      await s.tool("clean agents preview", "chat_clean_agents", side => session(side, { apply: false }), agent)
      await s.tool("read interest", "chat_read_interest", side => session(side, { channel_id: channelId(side), reason: "parity" }), agent)
      await s.tool("read request for unknown project", "chat_read_request", side => session(side, { project_id: NIL, reason: "parity" }), agent)
      await s.tool("decide unknown read request", "chat_read_decide", side => session(side, { request_id: NIL, decision: "rejected" }), agent)
      await s.tool("revoke unknown grant", "chat_read_revoke", side => session(side, { grant_id: NIL, reason: "parity" }), agent)
      await s.tool("take leadership", "chat_take_leadership", side => session(side, { channel_id: channelId(side), expected_leader_id: "nobody-parity", reason: "parity" }), agent)
      await s.tool("kick unknown participant", "chat_kick", side => session(side, { channel_id: channelId(side), participant_id: "nobody-parity", reason: "parity" }), agent)
      await s.tool("ack unknown mention", "chat_ack", side => session(side, { message_id: NIL }), agent)
      await s.tool("propose archive", "chat_propose_archive", side => session(side, { reason: "parity" }), agent)
      await s.tool("close channel", "chat_close_channel", side => session(side), agent)
      await s.tool("delete channel", "chat_delete_channel", side => session(side, { channel_id: channelId(side), reason: "parity" }), agent)
      await s.tool("team prepare without members", "team_prepare", side => session(side, { objective: "parity", members: [] }), agent)
      await s.tool("team join with invalid invitation", "team_join", side => session(side, { invitation: "invalid-invitation-parity" }), agent)
      await s.tool("team launch of unknown plan", "team_launch", side => session(side, { plan_id: NIL, digest: "0".repeat(64), human_instruction: "parity" }), agent)
      await s.tool("team close of unknown plan", "team_close", side => session(side, { plan_id: NIL, digest: "0".repeat(64), reason: "parity" }), agent)
      await s.tool("team control of unknown plan", "team_control", side => session(side, { plan_id: NIL, member_id: NIL, expected_generation: 1, action: "stop" }), agent)
      await s.tool("team answer of unknown plan", "team_answer", side => session(side, { plan_id: NIL, member_id: NIL, expected_generation: 1, question_id: NIL, answers: {} }), agent)
      await s.tool("agents", "chat_agents", { limit: 20, offset: 0 }, agent)
    }
    await s.tool("team catalog", "team_catalog", {}, agent)
    await s.tool("unknown team", "team_status", { plan_id: NIL }, { error: true, asAgent: true })
    for (const path of ["series", "summary", "links"]) await s.http(`usage ${path}`, "GET", `/api/memory/usage/consumption/${path}`)
    await s.http("chat read requests", "GET", "/api/memory/chat/read-requests")
    await s.http("chat read grants", "GET", "/api/memory/chat/read-grants")
    await s.http("chat authority events", "GET", "/api/memory/chat/authority-events")
    await s.http("unknown team plan", "GET", `/api/memory/teams/${NIL}`)
    await s.http("validation", "POST", "/api/machines/enroll", { body: { hostname: 1 }, expect: [400, 422] })
    await s.tool("tool validation", "chat_set_nick", {}, { error: true })
    await s.http("denied without token", "GET", "/api/machines", { auth: "none", expect: 401 })
  },
  async reads(s) {
    await s.http("machines", "GET", "/api/machines", { expect: 200 })
    await s.http("collaboration", "GET", "/api/collaboration", { expect: 200 })
    await s.tool("channels", "chat_channels", { limit: 20, offset: 0 }, { asAgent: true })
  },
  probe: { method: "GET", path: "/api/machines" },
  tool: ["chat_channels", { limit: 5, offset: 0 }],
}
