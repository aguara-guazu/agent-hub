/**
 * Why a route or tool has no successful case. `pending` marks those that could succeed in the sandbox
 * and lack the case. The suite fails on a row without success that is not listed here, and on an entry
 * that no longer applies.
 */
const memory = paths => paths.map(path => path.replace(/^(\w+) ~\//, "$1 /api/memory/"))
const assistant = paths => paths.map(path => path.replace(/^(\w+) ~\//, "$1 /api/assistants/"))

export const REASONS = [
  { why: "notices, cases and drafts come from a scan that needs a model",
    keys: assistant(["GET ~/cases/:id", "GET ~/notices/:id", "POST ~/notices/:id/seen", "POST ~/slack/:id/approve"]) },
  { why: "the assistant profile stays paused: an active one is scanned by a 45 s timer, which no two runs reach at the same point",
    keys: assistant(["POST ~/projects/:project/chat", "POST ~/projects/:project/scan", "POST ~/work/:project", "POST ~/work/:project/:id/retry"]) },
  { why: "teams run agent CLIs, which the sandbox does not have",
    keys: [...assistant(["POST ~/teams/call"]), ...memory(["GET ~/teams/:planId", "GET ~/chat/agents/:sessionId/activity", "POST ~/teams/claude-session/code"]),
      "team_prepare", "team_launch", "team_answer", "team_control", "team_status", "team_join", "team_close", "hub_stop_confirm"] },
  { why: "the commit stops the core and would end the run", keys: ["POST /api/internal/hub-stop/commit", "POST /api/internal/update-drain/commit"] },
  { why: "only a core started by an update is admitted", keys: ["POST /api/internal/update-admit"] },
  { why: "it succeeds only while a drain waits for running work, which needs the memory worker or a team", keys: ["POST /api/internal/update-drain/pending/cancel"] },
  { why: "these exist only after a migration from the storage of earlier versions",
    keys: memory(["POST ~/backups/previous/notice", "POST ~/backups/previous/retire", "GET ~/migration/backups", "POST ~/migration/recover-copy", "POST ~/migration/restore"]) },
  { why: "no route of 1.0.1 writes the JSON export they read; a synthetic one has to be seeded", pending: true,
    keys: memory(["GET ~/backups/:id", "POST ~/restore/legacy"]) },
  { why: "a schedule run with a proposal needs the memory worker and a model",
    keys: memory(["POST ~/schedule-constraints/:id/lift", "POST ~/schedules/actions/:intentId/reconcile", "POST ~/schedules/deliveries/:id/retry", "GET ~/schedules/runs/:runId/decision",
      "POST ~/schedules/runs/:runId/approve", "POST ~/schedules/runs/:runId/reject", "POST ~/schedules/runs/:runId/repropose", "POST ~/schedules/runs/:runId/revise"]) },
  { why: "needs a model or its download, neither available",
    keys: [...memory(["POST ~/embeddings/native/install"]), "draft_profile", "rebuild_embeddings", "review_identity", "review_duplicate", "review_project_suggestion"] },
  { why: "recommends a provider among those configured; its only case runs with the module off", pending: true, keys: memory(["POST ~/defaults/provider"]) },
  { why: "tests a CLI that the sandbox does not have", keys: memory(["POST ~/extraction-cli/:provider/test", "POST ~/opencode/test"]) },
  { why: "needs an account on an external service",
    keys: [...memory(["GET ~/google/callback"]), "GET /api/oauth/callback", "sync_tasks", "repair_google"] },
  { why: "a project repository needs an https or ssh remote, and the sandbox reaches none",
    keys: [...memory(["POST ~/projects/:id/repositories", "PUT ~/projects/:id/repositories", "DELETE ~/projects/:id/repositories/:repoId", "PUT ~/projects/:id/repositories/:repoId",
      "GET ~/projects/:id/repositories/branches"]), "push_propose"] },
  { why: "needs a second hub over the network", keys: ["shared_join", "shared_version", "resolve_shared", "chat_interhub_join", "chat_interhub_escalate", "chat_interhub_resolve_escalation"] },
  { why: "needs voices found by processing a recording, which needs the memory worker", keys: memory(["POST ~/recordings/:id/voices/:voice"]) },
  { why: "needs several agents in a channel: with them, the reference lists another `activated_at` after a module cycle", pending: true,
    keys: [...memory(["POST ~/chat/coordinator", "POST ~/chat/kick"]), "chat_kick", "chat_ack", "chat_read_interest", "chat_read_request", "chat_read_decide", "chat_read_revoke"] },
  { why: "a batch is refused until its session is linked to the Hub, which only a CLI transcript does", keys: memory(["POST ~/usage/consumption/ingest"]) },
  { why: "needs a session with consumption; its only cases run with the module off", pending: true, keys: memory(["GET ~/usage/consumption/agent/:hubSessionId"]) },
  { why: "the endpoint takes every method only to refuse it", keys: memory(["DELETE ~/mcp", "PATCH ~/mcp", "PUT ~/mcp"]) },
  { why: "`fetch` does not send TRACE and no case sends QUERY", pending: true, keys: memory(["QUERY ~/mcp", "TRACE ~/mcp"]) },
]

/** Adds the reason to every route and tool without success; returns what the list gets wrong. */
export function explain(rows) {
  const listed = new Map(REASONS.flatMap(entry => entry.keys.map(key => [key, entry])))
  const problems = []
  for (const row of rows.filter(item => item.kind !== "command")) {
    const entry = listed.get(row.key)
    listed.delete(row.key)
    if (row.level === "success") {
      if (entry) problems.push(`${row.key} succeeds and is still listed in reasons.mjs`)
    } else if (entry) {
      row.reason = entry.why
      row.pending = Boolean(entry.pending)
    } else problems.push(`${row.key} has no successful case and no reason in reasons.mjs`)
  }
  return [...problems, ...[...listed.keys()].map(key => `${key} in reasons.mjs is not a route or tool`)]
}
