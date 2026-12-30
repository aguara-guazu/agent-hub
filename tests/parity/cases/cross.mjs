import { cp, mkdir, rm } from "node:fs/promises"
import { join } from "node:path"
import { Hub } from "../hub.mjs"
import { Normalizer } from "../lib.mjs"
import { ParityError } from "../session.mjs"
import { aliasedFiles, databaseContent, databases, homeFiles, recordingTracks, rowsOf, stateFiles } from "../state.mjs"

const MCP_HEADERS = { accept: "application/json, text/event-stream" }
const page = { limit: 100, offset: 0 }
const TOOLS = [
  ["health", {}], ["processing_status", {}], ["pending_summary", {}],
  ["list_entities", { kind: "project", ...page }], ["list_entities", { kind: "person", ...page }], ["list_entities", { kind: "document", ...page }],
  ["list_memories", { state: "active", ...page }], ["list_tasks", page], ["list_notes", {}], ["list_rules", {}], ["list_connectors", {}], ["list_jobs", page],
]

const copy = async (from, to) => {
  await rm(to, { recursive: true, force: true })
  await cp(from, to, { recursive: true, verbatimSymlinks: true, preserveTimestamps: true })
}

/** The writer leaves a complete profile: an enrolled daemon and a snapshot of its memory. */
async function write(hub) {
  await hub.start()
  try {
    const enrolled = await hub.request("POST", "/api/machines/enroll", { body: { hostname: "parity-cross" } })
    const made = await hub.request("POST", "/api/memory/backups", { body: {} })
    if (enrolled.status !== 200 || made.status !== 200) throw new ParityError(`cross / ${hub.label}: could not write the profile: enroll ${enrolled.status}, snapshot ${made.status}`)
    return { token: enrolled.body.token, snapshot: made.body.id }
  } finally { await hub.stop() }
}

/** Everything read from the data of `writer` by the implementation behind `hub`, before and after restoring. */
async function read(hub, written, { routes, masks }) {
  const seen = []
  const keep = (label, value) => seen.push({ label, value })
  const request = async (label, method, path, options = {}) => {
    const response = await hub.request(method, path, options)
    const mask = masks[`${method} ${path}`]
    seen.push({ label: `${label} (${method} ${path})`, response: mask ? { ...response, body: mask(response.body) } : response })
    return response
  }
  const reads = async stage => {
    await request(`${stage}: session`, "GET", "/api/auth/me")
    const bootstrap = await request(`${stage}: daemon with its token`, "GET", "/api/sync/bootstrap", { auth: "daemon" })
    for (const path of routes) await request(stage, "GET", path)
    for (const [name, args] of TOOLS) {
      const reply = await hub.request("POST", "/api/memory/mcp", { auth: "mcp", headers: MCP_HEADERS, body: { jsonrpc: "2.0", id: 1, method: "tools/call", params: { name, arguments: args } } })
      seen.push({ label: `${stage}: tool ${name} ${args.kind ?? ""}`, response: reply })
    }
    let originals = 0
    for (const { id: version } of await rowsOf(hub.root, "versions", "SELECT id FROM versions ORDER BY id")) {
      await request(`${stage}: file`, "GET", `/api/memory/files/${version}`)
      if ((await request(`${stage}: original`, "GET", `/api/memory/originals/${version}`)).status === 200) originals += 1
    }
    keep(`${stage}: recordings on disk`, await recordingTracks(hub.root))
    return { bootstrap: bootstrap.status, originals }
  }
  await mkdir(join(hub.root, "tmp"), { recursive: true })
  await cp(join(hub.root, "state/memory/backups", `${written.snapshot}.ahb`), join(hub.root, "tmp/cross.ahb"))
  hub.daemonToken = written.token
  let outcome
  await hub.start()
  try {
    outcome = { opened: await reads("opened") }
    const restored = await request("restore the snapshot", "POST", "/api/memory/restore", { body: { path: join(hub.root, "tmp/cross.ahb") } })
    outcome.restore = restored.status
    await hub.stop()
    await hub.start()
    outcome.restored = await reads("restored")
  } finally { await hub.stop() }
  keep("files under HOME", await homeFiles(hub.root))
  return { seen, outcome, files: await stateFiles(hub.root) }
}

function normalized(hub, { seen }, launcher) {
  const normalizer = new Normalizer({ root: hub.root, port: hub.port, launcher })
  const results = seen.map(({ label, value, response }) => ({ label, value: response ? normalizer.response(response) : normalizer.value(value) }))
  return { results, normalizer }
}

/**
 * Each implementation opens the profile the other wrote and restores its snapshot, next to a control where the
 * writer opens its own. Both openings start from one copy, at the same path and port: stored paths are absolute.
 */
export async function crossPhase(s, options) {
  const sides = Object.values(s.hubs)
  // Both writers are waited for: a difference in one must not leave the hubs of the other running.
  const outcomes = await Promise.allSettled(sides.map(async (writer, index) => {
    const other = sides[1 - index]
    const aside = `${writer.root}-aside`, pristine = `${writer.root}-pristine`
    await copy(writer.root, pristine)
    const written = await write(writer)
    await copy(writer.root, aside)
    const opened = []
    for (const commands of [writer.commands, other.commands]) {
      await copy(aside, writer.root)
      // Alterations of the data reach only what the other implementation opens, never the control.
      if (commands !== writer.commands) options.alter?.(writer.root, writer)
      const hub = new Hub({ label: `${commands === writer.commands ? writer.label : other.label} on ${writer.label} data`, root: writer.root, port: writer.port, commands, env: writer.extraEnv })
      const found = await read(hub, written, options)
      const view = normalized(hub, found, [writer.launcher, other.launcher])
      view.files = aliasedFiles(found.files, hub, view.normalizer)
      view.databases = {}
      for (const name of await databases(hub.root)) {
        view.databases[name] = databaseContent(join(hub.root, "state", name), new Normalizer({ root: hub.root, port: hub.port, frozen: view.normalizer }))
      }
      opened.push({ ...view, outcome: found.outcome })
    }
    const [control, candidate] = opened
    const { outcome } = control
    if (outcome.opened.bootstrap !== 200 || outcome.restore !== 200 || !outcome.restored.originals) {
      throw new ParityError(`cross / ${writer.label}: the writer cannot read its own profile: ${JSON.stringify(outcome)}`)
    }
    const check = (label, left, right) => s.check(`${other.label} reads ${writer.label} data, ${label}`, { left, right })
    for (let at = 0; at < Math.max(control.results.length, candidate.results.length); at += 1) {
      check(control.results[at]?.label ?? candidate.results[at].label, control.results[at], candidate.results[at])
    }
    check("files of the memory directory", control.files, candidate.files)
    check("database files", Object.keys(control.databases), Object.keys(candidate.databases))
    for (const [name, { schema, tables }] of Object.entries(control.databases)) {
      check(`${name} schema`, schema, candidate.databases[name].schema)
      for (const table of Object.keys(tables)) check(`${name} table ${table}`, tables[table], candidate.databases[name].tables[table])
    }
    await copy(pristine, writer.root)
    await Promise.all([aside, pristine].map(path => rm(path, { recursive: true, force: true })))
  }))
  const failed = outcomes.find(outcome => outcome.status === "rejected")
  if (failed) throw failed.reason
}
