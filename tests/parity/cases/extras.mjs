/* global Buffer */
import { setTimeout as sleep } from "node:timers/promises"
import { execFileSync } from "node:child_process"
import { mkdir, writeFile } from "node:fs/promises"
import { join } from "node:path"
import { backupMask } from "../lib.mjs"
import { SYNTHETIC } from "../hub.mjs"
import { NIL } from "../session.mjs"

const native = (s, ctx, side) => ({ agent_id: ctx.agent(side), native_id: "parity-native", session_key: "parity-native-session-key-000000000000" })
const PDF = "%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 72 72]>>endobj\ntrailer<</Root 1 0 R>>\n%%EOF\n"
const REQUEST = "00000000-0000-4000-8000-000000000003"

/** A repository with an https remote that is never contacted: the tracking refs are written locally. */
async function repository(root) {
  const path = join(root, "repo")
  await mkdir(path, { recursive: true })
  const env = { HOME: join(root, "home"), PATH: "/usr/bin:/bin", GIT_AUTHOR_DATE: "2026-03-02T15:00:00Z", GIT_COMMITTER_DATE: "2026-03-02T15:00:00Z" }
  const git = (...args) => execFileSync("/usr/bin/git", ["-C", path, "-c", "user.name=parity", "-c", "user.email=parity@example.invalid", ...args], { env })
  git("init", "-q", "-b", "main")
  await writeFile(join(path, "readme.txt"), "synthetic\n")
  git("add", ".")
  git("commit", "-qm", "synthetic")
  git("remote", "add", "origin", "https://example.invalid/parity.git")
  git("update-ref", "refs/remotes/origin/main", "HEAD")
  git("symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main")
  return path
}

/** Project repositories, local credentials and provider status. */
async function memoryExtras(s, ctx) {
  const base = side => `/api/memory/projects/${ctx.project(side)}`
  const repos = {}
  for (const side of ["left", "right"]) repos[side] = await repository(s.hubs[side].root)
  await s.http("project automation", "GET", side => `${base(side)}/automation`, { expect: 200 })
  await s.http("save project automation", "PUT", side => `${base(side)}/automation`, { body: { enabled: false, expected_version: null, channel_id: null }, expect: 200 })
  // Adding a repository asks its https or ssh remote for the default branch, which the sandbox cannot reach.
  const added = await s.http("add repository", "POST", side => `${base(side)}/repositories`, { body: side => ({ repo_path: repos[side], allowed_branches: ["main"] }), expect: 422 })
  await s.http("repository branches", "GET", side => `${base(side)}/repositories/branches?repo_path=${encodeURIComponent(repos[side])}`, { expect: 404 })
  const repo = side => added[side]?.repositories?.[0]?.id ?? added[side]?.id ?? NIL
  await s.http("update repository", "PUT", side => `${base(side)}/repositories/${repo(side)}`, { body: { allowed_branches: ["main", "release"] }, expect: 404 })
  const view = await s.http("read repositories", "GET", side => `${base(side)}/automation`, { expect: 200 })
  await s.http("replace repositories", "PUT", side => `${base(side)}/repositories`, { body: side => ({ repositories: [{ repo_path: repos[side], allowed_branches: ["main"] }], expected_ids_digest: view[side].repositories_digest }), expect: 422 })
  const replaced = await s.http("read replaced repositories", "GET", side => `${base(side)}/automation`, { expect: 200 })
  await s.http("delete repository", "DELETE", side => `${base(side)}/repositories/${replaced[side].repositories?.[0]?.id ?? NIL}`, { expect: 404 })

  await s.http("save kiro credential", "PUT", "/api/memory/credentials/kiro", { body: { api_key: "synthetic-kiro-key" }, expect: 200 })
  await s.http("kiro credential state", "GET", "/api/memory/credentials/kiro", { expect: 200 })
  await s.http("delete kiro credential", "DELETE", "/api/memory/credentials/kiro", { expect: 204 })
  await s.http("save deepseek credential", "PUT", "/api/memory/credentials/deepseek", { body: { api_key: "synthetic-deepseek-key" }, expect: 200 })
  await s.http("native embeddings state", "GET", "/api/memory/embeddings/native", { expect: 200 })
  await s.http("cancel native embeddings download", "POST", "/api/memory/embeddings/native/cancel", { body: {}, expect: 200 })
  for (const provider of ["claude_code", "codex_cli", "kiro"]) await s.http(`extraction CLI ${provider}`, "GET", `/api/memory/extraction-cli/${provider}`, { expect: 200, mask: checkedAt })
  await s.http("test missing extraction CLI", "POST", "/api/memory/extraction-cli/claude_code/test", { body: { model: "sonnet" }, expect: 409 })
  await s.http("opencode state", "GET", "/api/memory/opencode", { expect: 200 })
  await s.http("test missing opencode", "POST", "/api/memory/opencode/test", { body: { model: "parity/model" }, expect: 409 })
  await s.http("save AI settings", "PUT", "/api/memory/ai", { body: { extraction: "disabled", extraction_model: "", embeddings_enabled: false, embedding_model: "none", ollama_url: "http://127.0.0.1:1", remote_processing_enabled: false } })
  await s.http("previous backup", "GET", "/api/memory/backups/previous", { expect: 200 })
  await s.http("acknowledge restore warnings", "POST", "/api/memory/restore-warnings/ack", { body: { ids: [] }, expect: 200 })
  const pdf = await s.tool("import PDF", "import_file", { filename: "parity.pdf", data_base64: Buffer.from(PDF).toString("base64"), title: "Parity PDF", description: "Synthetic page", kind: "document", project_ids: [] })
  await s.http("PDF page", "GET", side => `/api/memory/files/${pdf[side]?.version_id}/pages/1`, { expect: 200 })
  const jobs = await s.tool("list jobs", "list_jobs", { limit: 5, offset: 0 })
  const job = side => (jobs[side]?.items ?? jobs[side]?.jobs ?? jobs[side] ?? [])[0]?.id ?? NIL
  await s.http("job report", "GET", side => `/api/memory/jobs/${job(side)}/report`, { expect: 200, mask: readableInstants })
}

/** The report link carries its instants percent-encoded; the colons are written out so they compare as instants. */
const readableInstants = body => typeof body?.url === "string" ? { ...body, url: body.url.replaceAll("%3A", ":") } : body

/** The instant of the check is the only value of a CLI status that is not stored. */
const checkedAt = body => typeof body?.checked_at === "string" ? { ...body, checked_at: "<checked>" } : body

/** Owner and hook routes of agents and assistants that need no model or external account. */
async function agentExtras(s, ctx) {
  const extra = await s.http("enroll a machine to delete", "POST", "/api/machines/enroll", { body: { hostname: "parity-removed", os: "test", daemon_version: "1.0.1" }, expect: 200 })
  await s.http("delete machine", "DELETE", side => `/api/machines/${extra[side].machine.id}`)
  await s.http("native lifecycle probe", "POST", "/api/memory/chat/native", { auth: "daemon", body: side => ({ agent_id: ctx.agent(side), native_id: "parity-native", session_key: "parity-native-session-key-000000000000", cwd: `${s.hubs[side].root}/home`, at: new Date().toISOString(), event: "Probe" }), expect: 200 })
  await s.http("native lifecycle start", "POST", "/api/memory/chat/native", { auth: "daemon", body: side => ({ agent_id: ctx.agent(side), native_id: "parity-native", session_key: "parity-native-session-key-000000000000", cwd: `${s.hubs[side].root}/home`, at: new Date().toISOString(), event: "SessionStart" }), expect: 200 })
  await s.http("claude session", "GET", "/api/memory/teams/claude-session", { expect: 200 })
  await s.http("claude session login", "POST", "/api/memory/teams/claude-session/login", { body: {}, expect: 200 })
  await s.http("claude session cancel", "POST", "/api/memory/teams/claude-session/cancel", { body: {}, expect: 200 })
  const route = suffix => side => `/api/assistants/projects/${ctx.project(side)}${suffix}`
  // The assistants suite leaves the profile paused: an active one is scanned by a 45 s background timer.
  await s.http("assistant project chat message", "POST", route("/chat"), { body: { text: "synthetic question" }, expect: 409 })
  await s.http("assistant project scan", "POST", route("/scan"), { body: {}, expect: 409 })
  await s.http("assistant project shadow", "POST", route("/shadow"), { body: {} })
  await s.http("assistant close comparison", "POST", side => `/api/assistants/automations/${ctx.project(side)}/close/compare`, { body: {} })
  await s.http("restore dismissed cases", "POST", "/api/assistants/cases/restore", { body: { ids: [NIL] } })
  await s.http("assign assistant work", "POST", side => `/api/assistants/work/${ctx.project(side)}`, { body: { role: "pm", objective: "synthetic objective", request_id: REQUEST }, expect: 409 })
}

/** Hand-over of the Hub to an update or a quit, always cancelled so the Hub stays open. */
async function internal(s) {
  const drain = { auth: "drain" }
  await s.http("update hint", "GET", "/api/internal/update-hint?after=0&wait=0", { ...drain, expect: 204 })
  await s.http("announce update", "POST", "/api/internal/update-hint/announce", { ...drain, body: { version: "1.0.1" }, expect: 200 })
  const lease = await s.http("begin update drain", "POST", "/api/internal/update-drain", { ...drain, body: {}, expect: 200, mask: drainLease })
  const held = side => ({ lease: lease[side].lease, generation: lease[side].generation })
  await s.http("confirm update drain", "POST", "/api/internal/update-drain/confirm", { ...drain, body: side => ({ ...held(side), boot_id: lease[side].boot_id }), expect: 200, mask: drainLease })
  await s.http("cancel update drain", "POST", "/api/internal/update-drain/cancel", { ...drain, body: held, expect: 200 })
  await s.http("cancel pending update", "POST", "/api/internal/update-drain/pending/cancel", { ...drain, body: {}, expect: [200, 409] })
  await s.http("admit outside a start", "POST", "/api/internal/update-admit", { ...drain, body: side => ({ transaction_id: "parity", boot_id: lease[side].boot_id }), expect: 409 })
  await s.http("begin shutdown", "POST", "/api/internal/update-drain/shutdown", { ...drain, body: {}, expect: 200 })
  await s.http("cancel shutdown", "POST", "/api/internal/update-drain/shutdown/cancel", { ...drain, body: {}, expect: 200 })
  const stop = await s.http("request hub stop", "POST", "/api/internal/hub-stop", { ...drain, body: { source_id: REQUEST, reason: "quit" }, mask: drainLease })
  const stopping = side => ({ stop_id: stop[side]?.stop_id ?? stop[side]?.id ?? NIL })
  // The quit backup runs after the reply and holds the admission barrier: until it ends, draining and cancelling answer 409.
  await s.both(async hub => {
    for (let attempt = 0; attempt < 600; attempt += 1) {
      if (!(await hub.request("GET", "/api/internal/hub-stop/status", drain)).body?.backup_pending) return
      await sleep(50)
    }
  })
  await s.http("hub stop status", "GET", "/api/internal/hub-stop/status", { ...drain, expect: 200, mask: drainLease })
  await s.http("retry hub stop", "POST", "/api/internal/hub-stop/retry", { ...drain, body: stopping, mask: drainLease })
  await s.http("drain hub stop", "POST", "/api/internal/hub-stop/drain", { ...drain, body: stopping, expect: 200, mask: drainLease })
  await s.http("cancel hub stop", "POST", "/api/internal/hub-stop/cancel", { ...drain, body: stopping, mask: drainLease })
  await s.http("health after the hand-over", "GET", "/health", { auth: "none", expect: 200 })
}

/** Milliseconds left of a lease depend on how long the request took. */
function drainLease(body) {
  if (!body || typeof body !== "object") return body
  return Object.fromEntries(Object.entries(body).map(([key, value]) => [key, /^(remaining_ms|expires_in_ms)$/.test(key) && Number.isInteger(value) && value > 0 ? "<remaining>" : value]))
}

async function authExtras(s) {
  await s.http("desktop session", "POST", "/api/auth/desktop-session", { auth: SYNTHETIC.bootstrap, body: {}, expect: 200 })
  const account = { email: "parity-extra@example.invalid", password: "parity-password-0000" }
  await s.http("add user", "POST", "/api/identity/users", { body: { ...account, full_name: "Parity Person" }, expect: 200 })
  await s.http("login", "POST", "/api/auth/login", { auth: "none", body: account, expect: 200 })
}

async function recordingExtras(s) {
  const id = "00000000-0000-4000-8000-0000000000a1"
  const directory = side => join(s.hubs[side].root, "tmp", id)
  const track = { file: "mic.webm", started_at: "2026-01-05T10:00:00.000Z", bytes: 15 }
  await s.both(async (hub, side) => {
    await mkdir(directory(side), { recursive: true })
    await writeFile(join(directory(side), "mic.webm"), "synthetic audio")
    await writeFile(join(directory(side), "meta.json"), JSON.stringify({ schema: 1, id, title: "Parity recording", started_at: track.started_at, ended_at: "2026-01-05T10:00:30.000Z", tracks: { mic: track } }))
  })
  await s.http("register recording", "POST", "/api/memory/recordings", { body: side => ({ directory: directory(side) }), expect: 201 })
  await s.http("registered recording", "GET", "/api/memory/recordings", { expect: 200 })
  await s.http("delete audio of a queued recording", "DELETE", `/api/memory/recordings/${id}/audio`, { expect: 409 })
  const jobs = await s.tool("jobs with the recording", "list_jobs", { limit: 100, offset: 0 })
  const job = side => jobs[side].items?.find(item => item.kind === "recording")?.id ?? NIL
  await s.tool("cancel recording job", "cancel_job", side => ({ id: job(side) }))
  await s.http("delete recording audio", "DELETE", `/api/memory/recordings/${id}/audio`, { expect: 200 })
}

async function snapshot(s, ctx) {
  const made = await s.http("snapshot to restore", "POST", "/api/memory/backups", { body: {}, expect: 200, mask: backupMask })
  ctx.snapshot = side => made[side].id
}

/** Two agents of one project in a channel and a third one outside it. */
async function chatExtras(s, ctx) {
  const members = {}
  for (const [name, conversation, folder] of [["lead", 6, "home"], ["peer", 7, "home"], ["outsider", 8, "tmp"]]) {
    const own = { asAgent: true, conversation }
    const joined = await s.tool(`${name} joins chat`, "chat_join", side => ({ path: `${s.hubs[side].root}/${folder}` }), own)
    const key = side => ({ session_key: joined[side].session_key })
    const nick = await s.tool(`${name} sets nickname`, "chat_set_nick", side => ({ ...key(side), nickname: `parity-extra-${name}` }), own)
    members[name] = { own, key, id: side => nick[side].session?.id ?? NIL }
  }
  const { lead, peer, outsider } = members
  const made = await s.tool("lead creates channel", "chat_create_channel", side => ({ ...lead.key(side), name: "extras", description: "synthetic" }), lead.own)
  const channel = side => made[side]?.channel?.id ?? made[side]?.id
  await s.tool("peer joins channel", "chat_create_channel", side => ({ ...peer.key(side), name: "extras", description: "synthetic" }), peer.own)
  const sent = await s.tool("lead mentions peer", "chat_send", side => ({ ...lead.key(side), channel_id: channel(side), title: "Extras thread", text: "synthetic mention", mentions: [peer.id(side)], request_id: "parity-extras-1" }), lead.own)
  const inbox = await s.tool("peer reads inbox", "chat_inbox", side => ({ ...peer.key(side), unread_only: false, limit: 20, offset: 0 }), peer.own)
  const mention = side => inbox[side].items?.[0]?.id ?? sent[side]?.message_id ?? NIL
  await s.tool("peer acks mention", "chat_ack", side => ({ ...peer.key(side), message_id: mention(side) }), peer.own)
  await s.tool("peer declares interest", "chat_read_interest", side => ({ ...peer.key(side), channel_id: channel(side), reason: "parity" }), peer.own)
  const asked = await s.tool("outsider asks to read", "chat_read_request", side => ({ ...outsider.key(side), project_id: ctx.project(side), reason: "parity" }), outsider.own)
  const request = side => asked[side].request_id ?? asked[side].request?.id ?? asked[side].id ?? NIL
  const decided = await s.tool("lead grants read", "chat_read_decide", side => ({ ...lead.key(side), request_id: request(side), decision: "grant", person_instruction: "parity" }), lead.own)
  await s.tool("lead revokes read", "chat_read_revoke", side => ({ ...lead.key(side), grant_id: decided[side].grant_id ?? decided[side].grant?.id ?? decided[side].id ?? NIL, reason: "parity" }), lead.own)
  await s.http("person designates coordinator", "POST", "/api/memory/chat/coordinator", { body: side => ({ channel_id: channel(side), participant_id: peer.id(side), expected_leader_id: lead.id(side) }), expect: 200 })
  await s.tool("new leader kicks", "chat_kick", side => ({ ...peer.key(side), channel_id: channel(side), participant_id: lead.id(side), reason: "parity" }), peer.own)
  await s.http("person kicks", "POST", "/api/memory/chat/kick", { body: side => ({ channel_id: channel(side), participant_id: peer.id(side), reason: "parity" }), expect: 200 })
  ctx.peer = peer.id
}

async function projectExtras(s) {
  const made = []
  for (const title of ["Parity merge source", "Parity merge destination"]) {
    const entity = await s.tool(`create ${title}`, "create_entity", { kind: "project", title, data: {} })
    const read = await s.tool(`read ${title}`, "get_entity", side => ({ id: entity[side].id }))
    made.push(side => ({ id: entity[side].id, updated_at: read[side].updated_at ?? read[side].entity?.updated_at }))
  }
  const [source, destination] = made
  await s.tool("save project company", "save_project_company", side => ({ project_id: destination(side).id, expected_updated_at: destination(side).updated_at, company: { title: "Parity Company", description: "synthetic" } }))
  const current = []
  for (const project of made) {
    const read = await s.tool("read before merge", "get_entity", side => ({ id: project(side).id }))
    current.push(side => read[side].updated_at ?? read[side].entity?.updated_at)
  }
  await s.tool("merge projects", "merge_projects", side => ({ from_id: source(side).id, into_id: destination(side).id, expected_from_updated_at: current[0](side), expected_into_updated_at: current[1](side) }))
}

async function googleExtras(s) {
  const path = side => join(s.hubs[side].root, "tmp", "google-client.json")
  await s.both((hub, side) => writeFile(path(side), JSON.stringify({ installed: { client_id: "parity.apps.googleusercontent.com", client_secret: "synthetic", redirect_uris: ["http://localhost"] } })))
  const imported = await s.tool("import google client", "import_google_client", side => ({ path: path(side) }))
  const source = side => imported[side].connector_id ?? NIL
  await s.tool("connect google source", "connect_google", side => ({ id: source(side) }))
  await s.http("start google authorization", "POST", side => `/api/memory/connectors/${source(side)}/google/start`, { body: {}, expect: 200 })
  await s.tool("repair google source", "repair_google", side => ({ id: source(side) }))
}

async function usageExtras(s, ctx) {
  const daemon = { auth: "daemon" }
  const bind = { action: "bind", provider: "anthropic", sample_started_at: "2026-01-05T10:00:00.000Z" }
  await s.http("bind installed usage", "POST", "/api/memory/usage/installed", { ...daemon, body: side => ({ agent_id: ctx.agent(side), ...bind }), expect: 200 })
  await s.http("bind session usage", "POST", "/api/memory/usage/native", { ...daemon, body: side => ({ ...native(s, ctx, side), ...bind }), expect: 200 })
  const event = side => ({
    dedupe_key: "parity-consumption-1", hub_session_id: ctx.peer(side), native_session_id: "parity-native", cli_kind: "claude_code", model: null, occurred_at: "2026-01-05T10:00:00.000Z",
    unit: "tokens", input: 10, output: 5, cache_write: 0, cache_write_1h: 0, cache_read: 0, credits: 0, context_tokens: null, context_window: null, context_pct: null,
    compaction: false, model_calls: 1, breakdown: {}, source: "file",
  })
  await s.http("ingest consumption", "POST", "/api/memory/usage/consumption/ingest", { ...daemon, body: side => ({ agent_id: ctx.agent(side), events: [event(side)] }), expect: 200 })
  await s.http("consumption of a session", "GET", side => `/api/memory/usage/consumption/agent/${ctx.peer(side)}?range=30d`, { expect: 200 })
}

export default {
  id: "extras",
  async flows(s, ctx) {
    await memoryExtras(s, ctx)
    await agentExtras(s, ctx)
    await authExtras(s)
    await recordingExtras(s)
    await s.tool("export memory", "export_backup", {}, { mask: backupMask })
    await chatExtras(s, ctx)
    await projectExtras(s)
    await googleExtras(s)
    await usageExtras(s, ctx)
    await internal(s)
    await s.http("backups after the extras", "GET", "/api/memory/backups", { mask: backupMask, expect: 200 })
    await snapshot(s, ctx)
  },
  async reads() {},
}
