/* global Buffer */
export const UUID = /[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/gi
const KEY_ID = /^[0-9a-f]{64}$/
export const INSTANT = /\d{4}-\d{2}-\d{2}(?:T| )\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?(?:Z|[+-]\d{2}:?\d{2})?/g
const TOKENS = [["native-session", /native:[0-9a-f]{64}/g], ["jwt", /eyJ[\w-]+\.[\w-]+\.[\w-]+/g], ["daemon-token", /ahd_[\w-]{16,}/g], ["printed-hash", /(?<=hash:\s+)(?:[0-9a-f]{64}|[0-9a-f]{16})\b/g], ["oauth-nonce", /(?<=[?&](?:code_challenge|state)=)[\w.~-]+/g]]
const QUARANTINED = /(backups\/quarantine\/)\d{13}-/g
/** The `-shm` index of a database that a restore set aside. SQLite keeps no data in it. */
export const SIDECAR = /backups\/quarantine\/[^/]*-shm$/
const sidecarWarning = item => typeof item?.path === "string" && SIDECAR.test(item.path)
const VOLATILE_HEADERS = new Set(["connection", "content-length", "date", "keep-alive", "transfer-encoding"])

/** Title sent by the case of the accepted lone surrogate difference; no other text is affected. */
export const SURROGATE_PROBE = "parity \ud83d probe"

/** An aliased value must still have the form the Hub gives it: the alias would hide any other. */
const hexDigest = value => typeof value === "string" && /^(?:[0-9a-f]{16}){1,4}$/.test(value)
const opaque = value => typeof value === "string" && /^\S{8,}$/.test(value)

/** Values that vary by nature, keyed by field name. `kind` keeps equality across responses of one hub. */
export const FIELD_RULES = [
  { field: /^(pid)$/, valid: value => Number.isInteger(value) && value > 0, kind: "pid", why: "process identifiers" },
  { field: /^(session_key)$/, valid: opaque, kind: "session-key", why: "random per-session secret" },
  { field: /^(encryption|signing|publicKey|public_key|origin_peer_public_key)$/, valid: opaque, kind: "public-key", why: "key pairs generated on first use" },
  { field: /./, match: /^[0-9a-f]{64}$/, when: /(^id$|_id$|identity|received_from|^owner$|^author$|^signer$|^issuer$|^heads$|^content_key$|^policy$|^message$)/, kind: "key-id", why: "identifiers derived from those keys" },
  { field: /^(recovery_phrase|invitation)$/, valid: value => typeof value === "string" && value.length >= 8, kind: "secret", why: "random secrets generated per project" },
  { field: /./, match: /^[A-Za-z0-9+/_-]{16,}={0,2}$/, when: /^(ciphertext|nonce|iv|salt|tag|signature|wrapped_key|ephemeral|enc)$/, kind: "ciphertext", why: "output of randomized encryption and signing" },
  { field: /^original_path$/, kind: "content-file", why: "file named after the hash of content that contains generated identifiers" },
  { field: /^(duration_ms|elapsed_ms)$/, valid: value => typeof value === "number" && value >= 0, kind: "duration", mask: true, why: "measured time" },
  { field: /^scope_key$/, valid: opaque, kind: "scope-key", why: "channel scope hashed from generated identifiers" },
  { field: /^guidance_version$/, valid: hexDigest, kind: "guidance-version", why: "hashed together with generated leader identifiers" },
  { field: /./, match: /^[\w-]{43}$/, when: /^code$/, kind: "join-code", why: "random inter-hub join code; error codes are shorter words and stay literal" },
  { field: /^(snapshot_hash|listed_hash|synced_hash|known_hash|last_snapshot_hash|last_listed_hash|expected_hash|applied_hash|memory_payload_hash|content_hash|request_hash|snapshot)$/, valid: hexDigest, kind: "snapshot-hash", why: "hash over content that contains generated identifiers" },
]

/** Largest gap accepted between the two hubs for an instant taken from the clock during the run. */
export const TOLERANCE_MS = 30_000
const EPOCH_FIELD = /(At|_at|_ms|[Uu]ntil|^next|^now)$/
/** Fields the Hub computes from the current time plus an interval, so they fall outside the run window. */
const RELATIVE_FIELDS = /^(archive_due_at|audio_expires_at|deadline_at|force_at)$/
const ZONED = /(Z|[+-]\d{2}:?\d{2})$/
/** A date-time without zone is what SQLite writes, which is UTC. */
const epoch = text => Date.parse(ZONED.test(text) ? text : `${text.replace(" ", "T")}Z`)

export function runWindow(startedAt = Date.now()) {
  return { from: startedAt - 60_000, to: () => Date.now() + 600_000 }
}

export const RULES = [
  "The sandbox root of each hub becomes <sandbox>; its HTTP port becomes <port>.",
  "The OAuth `state` and `code_challenge` query parameters become an alias: they are random per authorization.",
  "Snapshot hashes printed by the CLI after `hash:` become an alias.",
  "Session ids of native clients, hashed from the agent id, become an alias.",
  "UUIDs, JWTs and daemon tokens become an alias numbered by order of first appearance, per hub and for the whole run.",
  `Date-times are compared literally. Two that fall inside the run window may differ by ${TOLERANCE_MS / 1000} s; their format must match.`,
  `The fields ${RELATIVE_FIELDS.source} hold the current time plus an interval: the same tolerance applies to them outside the window.`,
  `Epoch milliseconds in fields matching ${EPOCH_FIELD.source} follow the same window and tolerance, as numbers.`,
  `Headers ignored: ${[...VOLATILE_HEADERS].join(", ")}. Every other header is compared.`,
  "Object key order is not compared; array order is.",
  `The text ${JSON.stringify(SURROGATE_PROBE)} and its well-formed form are the same: accepted difference of phase 1.`,
  "The millisecond in the name of a file under backups/quarantine is masked.",
  "A `-shm` file set aside in backups/quarantine, and the restore warning about it, are dropped: whether it is there depends on timing.",
  "The runtime and entry script, or the binary, that starts each hub's daemon becomes <launcher>; its arguments stay literal.",
  "A base64url string that decodes to a path inside the sandbox is compared decoded.",
  "In the assistant steps only, `last_scan`, `last_error` and the `model` summary (`gap`, `projects`) are masked: a 45 s wall-clock timer writes them.",
  "In the extras steps only, the milliseconds left of a drain lease and the instant of a CLI status are masked.",
  "In the final sweep only, the `cursor` of the scheduler feed is masked: it counts events whose number depends on timer ticks during the module cycles.",
  ...FIELD_RULES.map(rule => `Field ${(rule.when ?? rule.field).source}${rule.match ? ` holding ${rule.match.source}` : ""} becomes ${rule.mask ? "a mask" : "an alias"} (${rule.why}).`),
]

/**
 * Sizes and digests of a backup depend on the random identifiers and keys it stores. A value of the wrong
 * type or form is left as it is, so it still differs from the other side.
 */
export function backupMask(value, key = "") {
  if (Array.isArray(value)) return value.map(item => backupMask(item))
  if (value && typeof value === "object") return Object.fromEntries(Object.entries(value).map(([name, item]) => [name, backupMask(item, name)]))
  if (/(^|_)bytes$/.test(key) && Number.isInteger(value) && value > 0) return "<size>"
  if (/(sha256|hmac|mac)$/.test(key) && /^[0-9a-f]{64}$/.test(value)) return "<digest>"
  // Rows of these tables depend on when a background tick runs; the database comparison covers their content.
  if (/^(schedule_events|interhub_events|interhub_outbox)$/.test(key) && Number.isInteger(value) && value > 0) return "<count>"
  return value
}

/** Search breaks ties by identifier, which is random per hub: the evidence of a reply has no stable order. */
export function unorderedEvidence(body) {
  if (Array.isArray(body)) return body.map(unorderedEvidence)
  if (!body || typeof body !== "object") return body
  return Object.fromEntries(Object.entries(body).map(([key, value]) => [key, key === "evidence" && Array.isArray(value)
    ? [...value].sort((a, b) => `${a.title}\n${a.text}`.localeCompare(`${b.title}\n${b.text}`))
    : unorderedEvidence(value)]))
}

/** How a JSON document carried as text was serialized; a non-standard layout keeps its punctuation and spacing. */
export function jsonFormat(text, parsed) {
  if (text === JSON.stringify(parsed)) return "compact"
  for (const indent of [1, 2, 4, "\t"]) if (text === JSON.stringify(parsed, null, indent)) return `indent ${JSON.stringify(indent)}`
  return text.replace(/"(?:[^"\\]|\\.)*"/g, '"s"').replace(/-?\d+(\.\d+)?([eE][+-]?\d+)?/g, "0")
}

const literal = text => text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")
/** The quotes a path may carry inside a shell line or a configuration file. */
const QUOTE = `(?:\\\\?["'])?`

/**
 * How one hub is started: a runtime with its entry script, or a binary. Only those paths become `<launcher>`; the
 * arguments that follow stay literal.
 */
function launcherPattern({ runtime, entry }) {
  const word = path => `${QUOTE}${literal(path)}${QUOTE}`
  return new RegExp(entry ? `${word(runtime)}(\\s+${word(entry)}(?![\\w./-]))?` : `${QUOTE}${literal(runtime)}(?![\\w./-])${QUOTE}`, "g")
}

export class Normalizer {
  /** `frozen` reuses the aliases of another instance and names unknown identifiers by kind only. */
  constructor({ root = "", port = 0, frozen, launcher = frozen?.launchers } = {}) {
    // A profile written by one implementation and opened by the other names both.
    Object.assign(this, { root, port, launchers: [launcher ?? []].flat(), frozen: Boolean(frozen) })
    this.aliases = frozen?.aliases ?? new Map()
  }

  alias(kind, value) {
    if (this.frozen) return this.aliases.get(kind)?.get(value) ?? `<${kind}>`
    if (!this.aliases.has(kind)) this.aliases.set(kind, new Map())
    const known = this.aliases.get(kind)
    if (!known.has(value)) known.set(value, `<${kind}-${known.size + 1}>`)
    return known.get(value)
  }

  text(value) {
    // One accepted difference: this probe, once validated, may come back with U+FFFD for its lone surrogate.
    let result = value.replaceAll(SURROGATE_PROBE, SURROGATE_PROBE.toWellFormed())
    // A plan shows a configuration file as a diff, so a marker may sit between two elements.
    const gap = "(?:\\s|[+-](?=\\s))*"
    for (const launcher of this.launchers) {
      // The entry script listed apart from its runtime, as in the arguments of a configuration file.
      if (launcher.entry) result = result.replace(new RegExp(`(\\[${gap})(["'])${literal(launcher.entry)}\\2,${gap}`, "g"), "$1")
      result = result.replace(launcherPattern(launcher), "<launcher>")
    }
    if (this.root) result = result.replaceAll(this.root, "<sandbox>")
    if (this.port) result = result.replace(new RegExp(`(127\\.0\\.0\\.1|localhost)(:|%3A)${this.port}(?!\\d)`, "g"), "$1$2<port>")
    for (const [kind, pattern] of TOKENS) result = result.replace(pattern, match => this.alias(kind, match))
    // Upper case identifiers keep a mark: the alias alone would hide a change of case.
    // A quarantined copy is named after the millisecond it was set aside.
    result = result.replace(QUARANTINED, "$1<ms>-")
    return result.replace(UUID, match => this.alias("uuid", match.toLowerCase()) + (match === match.toLowerCase() ? "" : ":upper"))
  }

  value(value, field = "") {
    const rule = FIELD_RULES.find(candidate => candidate.field.test(field) && (!candidate.match || (candidate.when.test(field) && candidate.match.test(String(value)))))
    if (rule && value !== null && value !== "" && typeof value !== "object" && typeof value !== "boolean" && (rule.valid?.(value) ?? true)) {
      const name = rule.mask ? `<${rule.kind}>` : this.alias(rule.kind, `${typeof value}:${value}`)
      return typeof value === "string" ? name : `${name}:${typeof value}`
    }
    if (typeof value === "number" && value === this.port) return "<port:number>"
    if (typeof value === "string") {
      // Workspace identifiers are the base64url form of a path.
      const workspace = this.root && value.match(/^([a-z-]+:)?([\w-]{24,})$/)
      if (workspace) {
        const decoded = Buffer.from(workspace[2], "base64url").toString("utf8")
        if (decoded.includes(this.root)) return { "<base64url>": `${workspace[1] ?? ""}${this.text(decoded)}` }
      }
      // JSON carried inside a string (MCP tool results) is compared field by field.
      if (/^\s*[[{]/.test(value)) {
        try {
          const parsed = JSON.parse(value)
          return { "<json>": this.value(parsed, field), "<format>": jsonFormat(value, parsed) }
        } catch { /* plain text */ }
      }
      return this.text(value)
    }
    if (Array.isArray(value)) return value.filter(item => !sidecarWarning(item) && !this.launchers.some(launcher => item === launcher.entry)).map(item => this.value(item, field))
    if (!value || typeof value !== "object") return value
    const keys = Object.keys(value)
    // Keys that are identifiers cannot be ordered by their random value.
    const generated = name => KEY_ID.test(name) || name.match(UUID) !== null
    // Known identifiers order by alias; new ones by the fixed part of their value, ties keeping the order received.
    const stable = key => {
      if (!keys.some(generated)) return key
      return this.aliases.get("key-id")?.get(`string:${key}`) ?? JSON.stringify(value[key]).replace(INSTANT, "").replace(/[\w+/-]{16,}={0,2}/g, "") + key.replace(UUID, "")
    }
    return Object.fromEntries(keys.sort((a, b) => stable(a).localeCompare(stable(b))).map(key => [KEY_ID.test(key) ? this.alias("key-id", `string:${key}`) : this.text(key), this.value(value[key], key)]))
  }

  response({ status, headers = {}, body }) {
    const kept = Object.entries(headers)
      .filter(([name]) => !VOLATILE_HEADERS.has(name.toLowerCase()))
      .sort(([a], [b]) => a.localeCompare(b))
      .map(([name, header]) => [name.toLowerCase(), this.text(String(header))])
    return { status, headers: Object.fromEntries(kept), body: this.value(body) }
  }
}

/** Equal values, or two clock readings of the run that are close enough. */
function sameInstant(left, right, path, window) {
  if (!window) return false
  const field = path.replace(/(\[\d+\])+$/, "").split(".").pop()
  const current = value => RELATIVE_FIELDS.test(field) || (value >= window.from && value <= window.to())
  const close = (a, b) => Math.abs(a - b) <= TOLERANCE_MS && current(a) && current(b)
  if (typeof left === "number" && typeof right === "number") return EPOCH_FIELD.test(field) && close(left, right)
  if (typeof left !== "string" || typeof right !== "string") return false
  const shape = text => text.replace(INSTANT, match => match.replace(/\d/g, "d"))
  const others = right.match(INSTANT) ?? []
  return shape(left) === shape(right) && (left.match(INSTANT) ?? []).every((value, index) => value === others[index] || close(epoch(value), epoch(others[index])))
}

export function difference(left, right, window, path = "response") {
  if (Object.is(left, right) || sameInstant(left, right, path, window)) return null
  if (Array.isArray(left) && Array.isArray(right)) {
    for (let index = 0; index < Math.min(left.length, right.length); index += 1) {
      const found = difference(left[index], right[index], window, `${path}[${index}]`)
      if (found) return found
    }
    return left.length === right.length ? null : `${path}.length: ${left.length} !== ${right.length}`
  }
  if (left && right && typeof left === "object" && typeof right === "object") {
    for (const key of new Set([...Object.keys(left), ...Object.keys(right)])) {
      if (!(key in left)) return `${path}.${key}: only on the right`
      if (!(key in right)) return `${path}.${key}: only on the left`
      const found = difference(left[key], right[key], window, `${path}.${key}`)
      if (found) return found
    }
    return null
  }
  // Long texts are shown around their first differing character.
  let start = 0
  if (typeof left === "string" && typeof right === "string") while (left[start] === right[start]) start += 1
  const show = item => String(JSON.stringify(typeof item === "string" ? item.slice(Math.max(0, start - 60)) : item)).slice(0, 160)
  return `${path}: ${show(left)} !== ${show(right)}`
}
