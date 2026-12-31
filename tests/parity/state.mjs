/* global Buffer */
import { lstat, readdir, readFile, readlink, stat as follow } from "node:fs/promises"
import { createRequire } from "node:module"
import { join } from "node:path"
import { DatabaseSync } from "node:sqlite"
import { ROOT } from "./hub.mjs"
import { backupMask, INSTANT, jsonFormat, Normalizer, SIDECAR, unorderedEvidence, UUID } from "./lib.mjs"
import { content, digest } from "./payload.mjs"

const toml = createRequire(join(ROOT, "package.json"))("@iarna/toml")

/** What is left of an item without the parts that are random or timed. */
const stable = item => JSON.stringify(item).replace(INSTANT, "").replace(/[\w+/-]{32,}={0,2}/g, "")
const shape = item => stable(item).replace(UUID, "").replace(/-\d+>/g, ">")

/** Orders by shape; among equal shapes the aliases, which match across hubs, decide. */
export const byShape = items => items.map(item => [shape(item), stable(item), item])
  .sort((a, b) => a[0].localeCompare(b[0]) || a[1].localeCompare(b[1])).map(([, , item]) => item)

const canonical = value => value === null || typeof value !== "object" ? JSON.stringify(value)
  : Array.isArray(value) ? `[${value.map(canonical).join(",")}]`
    : `{${Object.keys(value).sort().map(key => `${JSON.stringify(key)}:${canonical(value[key])}`).join(",")}}`

/** Digests of a directory or a link, as the adapters take them to recognize what they wrote. */
async function tree(path) {
  const info = await lstat(path).catch(() => null)
  if (!info) return null
  if (info.isSymbolicLink()) return { symlink: await readlink(path) }
  if (!info.isDirectory()) return { file: digest(await readFile(path)) }
  const entries = {}
  for (const name of await readdir(path, { recursive: true })) {
    const child = join(path, name)
    const kind = await lstat(child)
    if (kind.isSymbolicLink()) entries[name] = `symlink:${await readlink(child)}`
    else if (!(await follow(child)).isDirectory()) entries[name] = digest(await readFile(child))
  }
  return { tree: entries }
}

/** The part of a configuration file the Hub owns, as its manifest defines it for each kind of region. */
function ownedRegion(kind, node) {
  if (kind !== "json_hooks") return node ?? null
  const own = group => group?.hooks?.some(hook => String(hook?.command).includes("--agenthub-memory-hook"))
  const mine = Object.entries(node ?? {}).map(([event, groups]) => [event, groups.filter(own)]).filter(([, groups]) => groups.length)
  return mine.length ? Object.fromEntries(mine) : null
}

/**
 * The ownership manifest records a digest of each managed region, which holds generated identifiers. A digest
 * that matches the region on disk is named; any other stays literal and differs from the other hub.
 */
export async function checkedManifest(text) {
  let result = text
  for (const [key, recorded] of Object.entries(JSON.parse(text).files ?? {})) {
    const [path, region = ""] = key.split("#")
    const [kind, keyPath = ""] = region.split(":")
    const parse = { json_value: JSON.parse, json_hooks: JSON.parse, toml_table: toml.parse }[kind]
    if (kind !== "tree" && !parse) continue
    const value = kind === "tree" ? await tree(path) : ownedRegion(kind, keyPath.split(".").reduce((node, name) => node?.[name], parse(await readFile(path, "utf8"))))
    if (value !== null && digest(canonical(value)) === recorded) result = result.replace(recorded, "<digest of the region on disk>")
  }
  return result
}

/** The daemon state lists its clients by their random identifier; the list is compared ordered by client kind. */
function agentOrder(text) {
  const manifest = JSON.parse(text)
  const format = jsonFormat(text.trimEnd(), manifest)
  if (format !== "indent 2" || !Array.isArray(manifest.agents)) return text
  manifest.agents.sort((a, b) => String(a.cli_kind).localeCompare(String(b.cli_kind)))
  return JSON.stringify(manifest, null, 2) + text.slice(text.trimEnd().length)
}

/** Everything under the sandbox HOME: what `enroll` and `sync` leave for the CLIs is read by other programs. */
export async function homeFiles(root) {
  const base = join(root, "home")
  const entries = await Promise.all((await readdir(base, { recursive: true })).map(async path => {
    const stat = await lstat(join(base, path))
    const entry = { path, mode: (stat.mode & 0o7777).toString(8) }
    if (stat.isSymbolicLink()) return { ...entry, link: await readlink(join(base, path)) }
    if (stat.isDirectory()) return { ...entry, directory: true }
    // Synthetic keys of the keychain stand-in are random per hub.
    if (path.startsWith(".parity-keychain/")) return { ...entry, content: "<secret>" }
    const read = content(await readFile(join(base, path)))
    if (path.endsWith(".agenthub/managed.json")) return { ...entry, content: await checkedManifest(read) }
    return { ...entry, content: path.endsWith("cli-state/managed.json") ? agentOrder(read) : read }
  }))
  // Some file names are hashes over generated identifiers.
  return byShape(entries.map(entry => ({ ...entry, path: entry.path.replace(/[0-9a-f]{32,}/g, "<hash>").replace(/\.[0-9a-f]{8}(?=(\.last)?\.bak$)/, ".<hash>") })))
}

/** Columns holding values derived from random keys or identifiers; type and length are still compared. */
const OPAQUE_COLUMN = /(hash|digest|mac|signature|secret|token|key|nonce|salt|identity|fingerprint)$/i
const OPAQUE_VALUE = /^[A-Za-z0-9+/_=-]{16,}$/
/** Salt and hash of a password; the algorithm and its parameters stay literal. */
const PASSWORD_HASH = /^(\$argon2[a-z]*\$[^$]+\$[^$]+)\$[A-Za-z0-9+/]{16,}\$[A-Za-z0-9+/]{16,}$/

/** Announcements sent in the background race the deletion of their channel. */
const deleted = (db, channel) => Boolean(db.prepare("SELECT 1 FROM chat_channels WHERE id=? AND deleted_at IS NOT NULL").get(channel))

/** Field names and value types; `kind` keeps its value. */
const structure = (value, name) => {
  if (value === null || Array.isArray(value)) return value === null ? null : "array"
  if (typeof value === "object") return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, structure(item, key)]))
  return name === "kind" ? value : typeof value
}

/** Rows and columns that depend on when background work runs. */
const TIMED_ROWS = {
  // Publications are processed concurrently, so their insertion order varies.
  shared_events: { omit: ["seq"], skip: () => false },
  schedule_events: { omit: ["seq", "id"], skip: row => row.type === "decisions.revoked" },
  interhub_events: {
    omit: ["seq", "id"],
    skip: (row, db) => ["project", "presence"].includes(JSON.parse(row.envelope).kind) && deleted(db, row.channel_id),
    // Presence is republished on a timer, with whatever state it finds: the layout of the announcements and the
    // agents they name are compared, each once. The first announcement of an agent also fixes its state.
    repeats: row => JSON.parse(row.envelope).kind === "presence",
  },
  // A presence announcement waits in the outbox only until the next timer pass sends it.
  interhub_outbox: { omit: [], skip: row => row.key.startsWith("presence:") },
  // Sequence positions of the inter-hub log count the rows above.
  p2p_sequence_state: { omit: [], skip: () => false, counters: () => ["interhub_events_seq"] },
  floors: { omit: [], skip: () => false, counters: row => row.kind === "interhub_events" ? ["seq"] : [] },
}

export function cell(normalizer, column, value) {
  if (typeof value === "bigint") return Number.isSafeInteger(Number(value)) ? normalizer.value(Number(value), column) : `<bigint>${value}`
  if (value instanceof Uint8Array) return { sha256: digest(Buffer.from(value)), binary_bytes: value.length }
  if (typeof value === "string" && PASSWORD_HASH.test(value)) return value.replace(PASSWORD_HASH, "$1$<salt>$<hash>")
  // Search breaks ties by random identifier, as in the replies.
  if (column === "evidence" && typeof value === "string") return unorderedEvidence({ evidence: normalizer.value(JSON.parse(value)) })
  if (OPAQUE_COLUMN.test(column) && typeof value === "string" && OPAQUE_VALUE.test(value)) return `<opaque:${value.length}>`
  return normalizer.value(value, column)
}

/** Schema and rows of one database, comparable across hubs: rows are ordered by their normalized shape. */
export function databaseContent(path, normalizer) {
  const db = new DatabaseSync(path, { readOnly: true })
  try {
    const schema = db.prepare("SELECT type,name,tbl_name,sql FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type,name").all().map(item => ({ ...item }))
    const virtual = schema.filter(item => /^CREATE VIRTUAL TABLE/i.test(item.sql ?? "")).map(item => item.name)
    const stored = item => item.type === "table" && !virtual.some(name => item.name === name || item.name.startsWith(`${name}_`))
    const tables = Object.fromEntries(schema.filter(stored).map(({ name }) => {
      const statement = db.prepare(`SELECT * FROM "${name}"`)
      statement.setReadBigInts(true)
      const rule = TIMED_ROWS[name]
      const seen = new Set(), announced = new Set()
      const once = entry => {
        const key = stable(entry)
        return !seen.has(key) && Boolean(seen.add(key))
      }
      const rows = []
      for (const row of statement.all().sort((a, b) => Number((a.seq ?? 0n) - (b.seq ?? 0n)))) {
        if (rule?.skip(row, db)) continue
        const normalized = Object.fromEntries(Object.entries(row).filter(([column]) => !rule?.omit.includes(column))
          .map(([column, value]) => [column, rule?.counters?.(row).includes(column) && value > 0n ? "<count>" : cell(normalizer, column, value)]))
        if (!rule?.repeats?.(row)) {
          rows.push(normalized)
          continue
        }
        const { session } = normalized.envelope["<json>"].payload.presence
        const { payload } = JSON.parse(row.envelope)
        const agent = `${row.channel_id} ${payload.presence.session.id}`
        rows.push(...[{ ...structure(normalized), session }].filter(once))
        if (!announced.has(agent)) rows.push(...[{ first_announcement: session, state: payload.presence.state }].filter(once))
        announced.add(agent)
      }
      return [name, byShape(rows)]
    }))
    return { schema, tables }
  } finally { db.close() }
}

/** A diagnostics file that records nothing but sidecars set aside. */
const onlySidecars = bytes => JSON.parse(bytes).warnings.every(warning => SIDECAR.test(warning.path ?? ""))

/** What two hubs cannot share: their key material, and everything in a snapshot that covers their identifiers. */
function unrelated(path, value) {
  if (path.startsWith("secrets/")) return value.replace(/[A-Za-z0-9+/_-]{32,}={0,2}/g, key => `<key:${key.length}>`)
  if (!path.startsWith("backups/")) return value
  if (typeof value !== "string") return "<binary>"
  return value.replace(/("(?:length|offset|size|total_[a-z_]+|[a-z_]*bytes)":\s*)\d+/g, '$1"<size>"')
    .replace(/("(?:value|[a-z0-9_]*(?:sha256|digest|hash|mac))":\s*")[0-9a-f]{64}"/g, '$1<digest>"')
    .replace(/originals\/[0-9a-f]{64}/g, "originals/<hash>")
    // A capture names its owner by the inode and birth time of the file it holds.
    .replace(/("(?:birth|ino|dev)":\s*")\d+"/g, '$1<owner>"')
}

/** Databases are compared by their rows; lock files and logs hold no data of the profile. */
const NOT_STATE_FILES = /\.(db|sqlite)(-wal|-shm|-journal)?$|\.lock(\.|$)|\.log$/

/**
 * Files of the memory directory: originals, recordings, snapshots and secrets. A name that is the hash of its
 * content is verified against it instead of being compared. `independent` is for two hubs that made their own
 * keys: the key material under secrets is then compared by length.
 */
export async function stateFiles(root, { independent = false } = {}) {
  const base = join(root, "state/memory")
  const entries = []
  for (const path of (await readdir(base, { recursive: true })).sort()) {
    if (NOT_STATE_FILES.test(path)) continue
    // Whether a restore finds a `-shm` index to set aside is timing, in either implementation.
    if (path === "backups/quarantine" || SIDECAR.test(path)) continue
    const stat = await lstat(join(base, path))
    const shown = path.replace(/[0-9a-f]{64}/g, "<hash>")
    const entry = { path: shown, mode: (stat.mode & 0o7777).toString(8) }
    if (stat.isSymbolicLink()) entries.push({ ...entry, link: await readlink(join(base, path)) })
    else if (stat.isDirectory()) entries.push({ ...entry, directory: true })
    else {
      const bytes = await readFile(join(base, path))
      if (path === "backups/restore-diagnostics.json" && onlySidecars(bytes)) continue
      const named = path.match(/[0-9a-f]{64}/)?.[0]
      entries.push({ ...entry, ...(named ? { matches_name: digest(bytes) === named } : {}), content: independent ? unrelated(path, content(bytes)) : content(bytes) })
    }
  }
  return entries
}

/** Names are random identifiers: entries are ordered after aliasing them with those the hub has already answered. */
export function aliasedFiles(entries, hub, known, mask = value => value) {
  const normalizer = new Normalizer({ root: hub.root, port: hub.port, frozen: known })
  // Aliases already given order the files they name; the rest keep the order of their shape.
  return byShape(entries.map(entry => mask(normalizer.value(entry)))).sort((a, b) => a.path.localeCompare(b.path, "en", { numeric: true }))
}

export async function compareStateFiles(session, label) {
  session.check(label, await session.both(async (hub, side) => aliasedFiles(await stateFiles(hub.root, { independent: true }), hub, session.normalizers[side], backupMask)))
}

/** Rows of `sql` in the database that holds `table`; the hub decides which file that is. */
export async function rowsOf(root, table, sql) {
  for (const name of await databases(root)) {
    const db = new DatabaseSync(join(root, "state", name), { readOnly: true })
    try {
      if (db.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?").get(table)) return db.prepare(sql).all()
    } finally { db.close() }
  }
  throw new Error(`no database under ${root} has the table ${table}`)
}

/** Each stored track, read from the directory its row names. */
export async function recordingTracks(root) {
  const rows = await rowsOf(root, "recordings", "SELECT id,directory,tracks FROM recordings ORDER BY id")
  return Promise.all(rows.map(async row => ({
    id: row.id,
    tracks: await Promise.all(Object.entries(JSON.parse(row.tracks)).map(async ([name, track]) => ({
      name, read: await readFile(join(row.directory, track.file)).then(digest, error => error.code),
    }))),
  })))
}

const DATABASE = /\.(db|sqlite)$/
/** Lock files hold no data. */
export const databases = async root => (await readdir(join(root, "state"), { recursive: true })).filter(path => DATABASE.test(path) && !path.includes(".lock.")).sort()

/** Both databases sets, with the identifiers already seen in responses keeping their alias. Hubs must be stopped. */
export async function compareDatabases(session) {
  const names = await session.both(hub => databases(hub.root))
  session.same("database files", names)
  for (const name of names.left) {
    const read = side => {
      const hub = session.hubs[side]
      return databaseContent(join(hub.root, "state", name), new Normalizer({ root: hub.root, port: hub.port, frozen: session.normalizers[side] }))
    }
    const found = { left: read("left"), right: read("right") }
    session.check(`${name} schema`, { left: found.left.schema, right: found.right.schema })
    for (const table of Object.keys(found.left.tables)) session.check(`${name} table ${table}`, { left: found.left.tables[table], right: found.right.tables[table] })
  }
}
