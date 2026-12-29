import { NIL } from "../session.mjs"

// A run is pending before it shows in `active_runs`, so completion is read from its events: one `run.started` is written by `run_now` itself.
function finished({ events, active_runs }) {
  const done = new Set(events.filter(event => event.type === "run.finished").map(event => event.run_id))
  return active_runs.length === 0 && events.every(event => event.type !== "run.started" || done.has(event.run_id))
}
const settled = s => s.settle("scheduled runs", "/api/memory/schedules/feed?after=0", finished)

export default {
  id: "schedules",
  async flows(s, ctx) {
    // One-off runs must fall within 366 days.
    const ahead = days => new Date(Math.floor(Date.now() / 86_400_000 + days) * 86_400_000).toISOString()
    await s.http("automation settings", "GET", "/api/automations", { expect: 200 })
    await s.http("save automation settings", "PUT", "/api/automations", { body: { notify_delivery: false, workday_hours: 6.5 }, expect: 200 })
    await s.http("read after settings", "GET", "/api/automations", { expect: 200 })
    const created = await s.tool("create schedule", "schedule_create", side => ({ project_id: ctx.project(side), template: "reminder", title: "Parity reminder", instructions: "Remind about parity.", params: { message: "parity reminder" }, recurrence: { type: "once", at: ahead(60) }, delivery: ["hub_inbox"], request_id: "parity-schedule-1" }), { asAgent: true })
    const daily = await s.tool("create daily schedule", "schedule_create", side => ({ project_id: ctx.project(side), template: "reminder", title: "Parity daily", instructions: "Daily.", params: { message: "parity daily" }, recurrence: { type: "daily", time: "09:00" }, delivery: ["hub_inbox"], request_id: "parity-schedule-2" }), { asAgent: true })
    await s.tool("read after create", "schedule_list", { limit: 20, offset: 0 }, { asAgent: true })
    if (!created.failed) {
      const id = result => side => result[side].schedule?.id ?? result[side].id
      ctx.schedule = id(created)
      const current = await s.tool("read schedule", "schedule_get", side => ({ schedule_id: ctx.schedule(side), runs: 5 }), { asAgent: true })
      const revision = side => (current[side].schedule ?? current[side]).revision
      const route = suffix => side => `/api/memory/schedules/${ctx.schedule(side)}${suffix}`
      const paused = await s.http("pause", "POST", route("/pause"), { body: side => ({ expected_revision: revision(side), reason: "parity" }) })
      const next = result => side => ({ expected_revision: result[side].revision })
      const resumed = await s.http("resume", "POST", route("/resume"), { body: next(paused) })
      const moved = await s.http("change recurrence", "PUT", route("/recurrence"), { body: side => ({ ...next(resumed)(side), recurrence: { type: "once", at: ahead(90) } }) })
      const delivered = await s.http("change delivery", "PUT", route("/delivery"), { body: side => ({ ...next(moved)(side), delivery: ["app_window"] }) })
      await s.http("run now", "POST", route("/run_now"), { body: { request_id: "parity-run-1" } })
      await settled(s)
      const runs = await s.http("runs", "GET", "/api/memory/schedules/runs")
      const run = side => (runs[side].items ?? runs[side].runs ?? runs[side])[0]?.id
      if (run("left")) {
        const path = suffix => side => `/api/memory/schedules/runs/${run(side)}${suffix}`
        await s.http("run detail", "GET", path(""))
        await s.http("mark read", "PUT", path("/read"), { body: {} })
        await s.http("mark unread", "DELETE", path("/read"))
        await s.http("run decision", "GET", path("/decision"), { expect: 404 })
      }
      await s.http("stale revision", "POST", route("/pause"), { body: { expected_revision: 999 }, expect: 409 })
      const latest = await s.tool("read before cancel", "schedule_get", side => ({ schedule_id: ctx.schedule(side) }), { asAgent: true })
      const cancelled = await s.http("cancel", "POST", route("/cancel"), { body: side => ({ expected_revision: (latest[side].schedule ?? latest[side]).revision ?? delivered[side].revision }) })
      await s.http("restore", "POST", route("/restore"), { body: next(cancelled) })
    }
    if (!daily.failed) {
      const id = side => daily[side].schedule?.id ?? daily[side].id
      const revision = side => (daily[side].schedule ?? daily[side]).revision
      const paused = await s.tool("tool pause", "schedule_pause", side => ({ schedule_id: id(side), expected_revision: revision(side) }), { asAgent: true })
      const resumed = await s.tool("tool resume", "schedule_resume", side => ({ schedule_id: id(side), expected_revision: paused[side]?.schedule?.revision ?? paused[side]?.revision ?? revision(side) }), { asAgent: true })
      const updated = await s.tool("tool update", "schedule_update", side => ({ schedule_id: id(side), expected_revision: resumed[side]?.schedule?.revision ?? resumed[side]?.revision ?? revision(side), title: "Parity daily renamed" }), { asAgent: true })
      await s.tool("tool run now", "schedule_run_now", side => ({ schedule_id: id(side), request_id: "parity-run-2" }), { asAgent: true })
      await settled(s)
      await s.tool("tool runs", "schedule_runs", { limit: 20, offset: 0 }, { asAgent: true })
      await s.tool("tool delete", "schedule_delete", side => ({ schedule_id: id(side), expected_revision: updated[side]?.schedule?.revision ?? updated[side]?.revision ?? revision(side) }), { asAgent: true })
      await s.tool("read after delete", "schedule_list", { limit: 20, offset: 0 }, { asAgent: true })
    }
    await s.http("feed", "GET", "/api/memory/schedules/feed")
    await s.http("feed since start", "GET", "/api/memory/schedules/feed?after=0")
    await s.http("delivery channels", "GET", "/api/memory/schedules/delivery-channels")
    await s.http("constraints", "GET", "/api/memory/schedule-constraints")
    await s.http("kick", "POST", "/api/memory/schedules/kick", { body: {} })
    await s.http("mark all read", "POST", "/api/memory/schedules/runs/read", { body: { read: true, all: true } })
    const agent = { asAgent: true }
    await s.tool("automation status", "project_automation_status", side => ({ project_id: ctx.project(side) }), agent)
    await s.tool("automation activation", "project_automation_activate", side => ({ project_id: ctx.project(side), enabled: false, human_instruction: "parity", expected_version: null, request_id: "parity-activation" }), agent)
    // Without a current delegation the proposal is refused.
    await s.tool("push proposal", "push_propose", side => ({ project_id: ctx.project(side), repo_path: `${s.hubs[side].root}/home`, branch: "main", local_sha: "0".repeat(40), reason: "parity", request_id: "parity-push" }), { ...agent, error: true })
    await s.http("project automation", "GET", side => `/api/memory/projects/${ctx.project(side)}/automation`)
    await s.tool("tool validation", "schedule_create", {}, { error: true, asAgent: true })
    await s.http("validation", "PUT", "/api/automations", { body: { workday_hours: 30 }, expect: [400, 422] })
    await s.http("missing schedule", "POST", `/api/memory/schedules/${NIL}/pause`, { body: { expected_revision: 1 }, expect: 404 })
    await s.http("denied without token", "GET", "/api/memory/schedules", { auth: "none", expect: 401 })
  },
  async reads(s) {
    await s.http("settings", "GET", "/api/automations", { expect: 200 })
    await s.http("schedules", "GET", "/api/memory/schedules", { expect: 200 })
    await s.http("runs", "GET", "/api/memory/schedules/runs", { expect: 200 })
  },
  probe: { method: "GET", path: "/api/memory/schedules" },
  tool: ["schedule_list", { limit: 5, offset: 0 }],
}
