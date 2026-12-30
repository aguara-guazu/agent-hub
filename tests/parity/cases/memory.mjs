/* global Buffer */
import { backupMask, SURROGATE_PROBE } from "../lib.mjs"
import { from, NIL } from "../session.mjs"

const DAY = "2026-03-02T15:00:00.000Z"

/** One read or write, plus an error where the input allows it, for the remaining tool families. */
async function families(s, ctx) {
  const jobs = await s.tool("jobs", "list_jobs", { limit: 20, offset: 0 }, { error: false })
  const job = side => (jobs[side].items ?? jobs[side])[0]?.id ?? NIL
  await s.tool("cancel job", "cancel_job", side => ({ id: job(side) }))
  await s.tool("retry job", "retry_job", side => ({ id: job(side) }))
  await s.tool("cancel unknown job", "cancel_job", { id: NIL })
  await s.tool("processing status", "processing_status", {}, { error: false })
  const found = await s.tool("find a fragment", "search", { query: "synthetic schema", mode: "text", unassigned: false, limit: 5, offset: 0 }, { error: false })
  const fragment = side => (found[side].items ?? found[side].results ?? found[side])[0]?.id ?? NIL
  await s.tool("evidence", "get_evidence", side => ({ fragment_id: fragment(side) }), { error: false })
  await s.tool("assign fragment", "assign_fragment", side => ({ fragment_id: fragment(side), project_ids: [ctx.project(side)] }))
  await s.tool("unknown evidence", "get_evidence", { fragment_id: NIL }, { error: true })
  await s.tool("context", "context", {}, { asAgent: true })
  await s.tool("health", "health", {})
  await s.tool("usage status", "usage_status", {})
  await s.tool("pending summary", "pending_summary", {})
  await s.tool("review queue", "review", { limit: 20, offset: 0 })
  await s.tool("suggest projects", "suggest_projects", side => ({ entity_id: ctx.source(side), query: "parity" }))
  // Needs a model provider, which no loopback-only sandbox has.
  await s.tool("draft profile", "draft_profile", side => ({ project_id: ctx.project(side), kind: "company" }), { error: true })
  await s.tool("save company of unknown project", "save_project_company", { project_id: NIL, expected_updated_at: "2026-01-01T00:00:00.000Z" }, { error: true })
  await s.tool("merge unknown projects", "merge_projects", { from_id: NIL, into_id: NIL, expected_from_updated_at: "2026-01-01T00:00:00.000Z", expected_into_updated_at: "2026-01-01T00:00:00.000Z" }, { error: true })
  const twin = await s.tool("create twin person", "create_entity", { kind: "person", allow_duplicate: true, title: "Parity Person", data: {}, project_ids: [] }, { error: false })
  await s.tool("infer identities", "infer_identities", {})
  await s.tool("identity proposals", "list_identity_proposals", { state: "pending", limit: 20, offset: 0 })
  await s.tool("dedupe people", "dedupe_people", {})
  await s.tool("duplicate proposals", "list_duplicate_proposals", { state: "pending", limit: 20, offset: 0 })
  await s.tool("review unknown duplicate", "review_duplicate", { id: NIL, decision: "rejected" }, { error: true })
  await s.tool("review unknown identity", "review_identity", { id: NIL, decision: "rejected" }, { error: true })
  await s.tool("merge people", "merge_people", side => ({ from_id: twin[side].id, into_id: ctx.person(side) }))
  await s.tool("read after merge", "list_entities", { kind: "person", limit: 20, offset: 0 }, { error: false })
  await s.tool("infer projects", "infer_projects", {})
  await s.tool("review unknown suggestion", "review_project_suggestion", { id: NIL, decision: "none" }, { error: true })
  await s.tool("project suggestions", "list_project_suggestions", { state: "pending", limit: 20, offset: 0 })
  await s.tool("tidy memory", "tidy_memory", { force: false, reason: "parity" })
  await s.tool("reprocess", "reprocess", { force: false })
  // Needs the embedding model, which is a download.
  await s.tool("rebuild embeddings", "rebuild_embeddings", {}, { error: true })
  await s.tool("diagnostic report", "diagnostic_report", { summary: "parity", observed: "synthetic", from: "2026-01-01T00:00:00.000Z", to: "2026-01-02T00:00:00.000Z" })
}

export default {
  id: "memory",
  async flows(s, ctx) {
    const project = await s.tool("create project", "create_entity", { kind: "project", allow_duplicate: false, title: "Parity project", data: { note: "synthetic" }, project_ids: [] }, { error: false })
    ctx.project = from(project, data => data.id)
    const person = await s.operation("create person", "create_entity", { kind: "person", allow_duplicate: false, title: "Parity Person", data: {}, project_ids: [] }, { expect: 200 })
    ctx.person = from(person, data => data.id)
    const source = await s.tool("import source", "import_source", side => ({ provider: "manual", account: "parity", external_id: "meeting-1", kind: "meeting", title: "Parity meeting", occurred_at: DAY, text: "The team agreed to keep the synthetic schema unchanged.", participants: [], project_ids: [ctx.project(side)], metadata: {} }), { error: false })
    ctx.source = from(source, data => data.id ?? data.entity_id)
    const file = await s.tool("import file", "import_file", side => ({ filename: "parity.txt", data_base64: Buffer.from("synthetic attachment for parity\n").toString("base64"), title: "Parity file", description: "Synthetic attachment", kind: "document", project_ids: [ctx.project(side)], annotations: [], infer_metadata: false }), { error: false })
    ctx.version = from(file, data => data.version_id ?? data.version?.id)
    const link = await s.tool("link entities", "link_entities", side => ({ from_id: ctx.person(side), to_id: ctx.project(side), type: "member_of", data: {}, evidence_ids: [] }), { error: false })
    await s.tool("read after link", "get_entity", side => ({ id: ctx.project(side) }), { error: false })
    await s.tool("unlink entities", "unlink_entities", side => ({ id: link[side].id }), { error: false })
    await s.tool("update entity", "update_entity", side => ({ id: ctx.project(side), title: "Parity project renamed" }), { error: false })
    await s.tool("read after update", "get_entity", side => ({ id: ctx.project(side) }), { error: false })
    const fact = await s.tool("remember", "remember", side => ({ key: "parity-decision", title: "Parity decision", text: "Keep the schema.", project_id: ctx.project(side), category: "decision", confidence: "confirmed", importance: 3, tags: ["parity"], evidence_ids: [], remote_processing: false }), { error: false })
    const listed = await s.tool("read after remember", "list_memories", { state: "active", query: "schema", limit: 20, offset: 0 }, { error: false })
    const memory = side => (listed[side].items ?? listed[side])[0]
    await s.tool("pin memory", "manage_memory", side => ({ id: memory(side).id ?? fact[side].id, action: "pin", reason: "parity", expected_updated_at: memory(side).updated_at }))
    await s.tool("write note", "write_note", side => ({ text: "parity synthetic note", project_id: ctx.project(side), state: "working" }), { asAgent: true })
    await s.tool("read after note", "list_notes", {})
    await s.tool("finish notes", "finish_notes", { state: "done", summary: "done", reason: "explicit" }, { asAgent: true })
    const task = await s.tool("save task", "save_task", side => ({ project_id: ctx.project(side), title: "Parity task", description: "synthetic", status: "todo", origin: "manual" }), { error: false })
    ctx.task = from(task, data => data.id ?? data.task?.id)
    await s.tool("read after task", "get_task", side => ({ id: ctx.task(side) }), { error: false })
    await s.tool("move task", "save_task", side => ({ id: ctx.task(side), status: "done", note: "closed by parity" }), { error: false })
    await s.tool("task stats", "task_stats", {})
    const collection = await s.tool("create collection", "create_entity", side => ({ kind: "collection", allow_duplicate: false, title: "Parity collection", data: { fields: [{ key: "key", label: "Key", type: "text" }] }, project_ids: [ctx.project(side)] }), { error: false })
    const rule = await s.tool("create rule", "create_rule", side => ({ collection_id: collection[side].id, name: "parity rule", instructions: "Extract nothing.", project_ids: [ctx.project(side)], enabled: false }))
    await s.tool("read after rule", "list_rules", {})
    if (!rule.failed) await s.tool("update rule", "update_rule", side => ({ id: rule[side].id, name: "parity rule renamed" }))
    const record = await s.tool("add record", "add_record", side => ({ collection_id: collection[side].id, values: { key: "value" }, evidence_ids: [] }))
    if (!record.failed) await s.tool("update record", "update_record", side => ({ id: record[side].id, values: { key: "changed" } }))
    await s.tool("read after record", "list_records", side => ({ collection_id: collection[side].id, limit: 20, offset: 0 }))
    const extra = await s.tool("create disposable", "create_entity", { kind: "fact", allow_duplicate: false, title: "Disposable", data: {}, project_ids: [] }, { error: false })
    await s.tool("delete entity", "delete_entity", side => ({ id: extra[side].id }))
    await s.tool("read after delete", "get_entity", side => ({ id: extra[side].id }), { error: true })
    const second = await s.tool("create second project", "create_entity", { kind: "project", allow_duplicate: false, title: "Parity spare", data: {}, project_ids: [] }, { error: false })
    ctx.spare = from(second, data => data.id)
    await s.http("archive project", "PUT", side => `/api/memory/projects/${ctx.spare(side)}/archive`, { body: { state: "archived", version: 0 }, expect: 200 })
    await s.http("status", "GET", "/api/memory/status")
    await s.http("search route", "POST", "/api/memory/search", { body: { query: "schema", limit: 10, offset: 0 }, expect: 200 })
    const backup = await s.http("create backup", "POST", "/api/memory/backups", { body: {}, mask: backupMask })
    await s.http("list backups", "GET", "/api/memory/backups", { mask: backupMask })
    const stored = side => `/api/memory/backups/${backup[side].id}`
    await s.http("download backup", "GET", side => `${stored(side)}/download`, { mask: backupMask, expect: 200 })
    // This route serves only the `.json` exports of older versions; 1.0.1 answers 500 for a snapshot.
    await s.http("read legacy export of a snapshot", "GET", stored, { expect: 500 })
    await s.tool("export backup", "export_backup", {}, { mask: backupMask })
    await families(s, ctx)
    await s.tool("tool validation", "create_entity", { kind: "nothing" }, { error: true })
    // Cases of the differences accepted in accepted.mjs.
    await s.tool("accepted: validated title with a lone surrogate", "create_entity", { kind: "note", allow_duplicate: true, title: SURROGATE_PROBE, data: {}, project_ids: [] }, { error: false })
    const deep = JSON.parse(`${"[".repeat(1001)}${"]".repeat(1001)}`)
    await s.tool("accepted: document nested beyond 1000 levels", "create_entity", { kind: "nothing", data: { deep } }, { error: true })
    await s.operation("route validation", "write_note", {}, { expect: [400, 422] })
    await s.http("denied without token", "POST", "/api/memory/call", { auth: "none", body: { operation: "list_notes", input: {} }, expect: 401 })
    await s.rpc("denied MCP credential", "tools/list", {}, { auth: "wrong-credential", expect: 401 })
    await s.tool("missing entity", "get_entity", { id: NIL }, { error: true })
  },
  async reads(s, ctx) {
    await s.tool("projects", "list_entities", { kind: "project", limit: 50, offset: 0 }, { error: false })
    await s.tool("project", "get_entity", side => ({ id: ctx.project(side) }), { error: false })
    await s.tool("memories", "list_memories", { state: "active", limit: 20, offset: 0 }, { error: false })
    await s.tool("tasks", "list_tasks", { limit: 20, offset: 0 }, { error: false })
    await s.tool("search", "search", { query: "synthetic schema", mode: "text", unassigned: false, limit: 10, offset: 0 }, { error: false })
    await s.tool("versions", "list_versions", side => ({ entity_id: ctx.source(side), limit: 10, offset: 0 }))
    await s.tool("timeline", "timeline", side => ({ project_id: ctx.project(side), limit: 20, offset: 0 }))
    await s.tool("file", "get_file", side => ({ version_id: ctx.version(side), include_content: true }))
    await s.http("file route", "GET", side => `/api/memory/files/${ctx.version(side)}`)
    await s.http("original route", "GET", side => `/api/memory/originals/${ctx.version(side)}`)
  },
  probe: { method: "POST", path: "/api/memory/call", body: { operation: "list_notes", input: {} } },
  tool: ["list_entities", { limit: 5, offset: 0 }],
}
