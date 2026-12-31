// Records what the published version, built, answers for synthetic inputs.
// AGENTHUB_REFERENCE=<its folder> node rust/crates/hub-contracts/tests/fixtures/generate.mjs
import { createRequire } from "node:module"
import process from "node:process"
import { pathToFileURL, URL } from "node:url"
import { writeFile } from "node:fs/promises"
import { gzipSync } from "node:zlib"

const root = pathToFileURL(`${process.env.AGENTHUB_REFERENCE}/`)
const load = path => import(new URL(path, root).href)
const memory = await load("packages/memory/dist/contracts.js")
const shared = await load("packages/shared/dist/index.js")
const assistants = await load("packages/shared/dist/assistants.js")
const modules = await load("packages/shared/dist/modules/index.js")

const { z } = createRequire(new URL("packages/memory/package.json", root))("zod")

const SYSTEM_ZONE = Intl.DateTimeFormat().resolvedOptions().timeZone
const UUID = "11111111-2222-4333-8444-555555555555"
const OTHER = "99999999-2222-4333-8444-555555555555"

/** Long runs are stored as `{"$repeat": [character, count]}` and long lists as `{"$fill": [item, count]}`. */
const repeat = (character, count) => ({ $repeat: [character, count] })
const fill = (item, count) => ({ $fill: [item, count] })

function expand(value) {
  if (Array.isArray(value)) return value.map(expand)
  if (!value || typeof value !== "object") return value
  if (value.$repeat) return value.$repeat[0].repeat(value.$repeat[1])
  if (value.$fill) return Array.from({ length: value.$fill[1] }, () => expand(value.$fill[0]))
  return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, expand(item)]))
}

function compact(value) {
  if (typeof value === "string" && value.length > 60 && [...value].every(c => c === [...value][0])) return repeat([...value][0], [...value].length)
  if (Array.isArray(value)) {
    if (value.length > 20 && value.every(item => JSON.stringify(item) === JSON.stringify(value[0]))) return fill(compact(value[0]), value.length)
    return value.map(compact)
  }
  if (!value || typeof value !== "object") return value
  return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, compact(item)]))
}

const POOL = [
  null, true, false, 0, 1, -1, 1.5, 2.0, 4, 5, 10, 11, 100, 101, 1440, 1441, Number("9007199254740993"), Number("-9007199254740993"),
  "", " ", "x", "  x  ", "\u00a0\ufeffx\u0085", "0", "7", " 12 ", "0x1A", "1e2", "Infinity", "abc", "12abc", ".5", "5.",
  UUID, UUID.toUpperCase(), "00000000-0000-0000-0000-000000000000", "11111111-2222-0333-8444-555555555555",
  "2026-12-29", "2024-02-29", "2026-02-29", "2026-12-29T10:00:00Z", "2026-12-29T10:00Z", "2026-12-29T10:00:00.123-03:00", "2026-12-29T10:00:00", "2026-12-29 10:00:00Z", "2026-12-29T24:00:00Z",
  "a@b.co", "a..b@b.co", ".a@b.co", "a@b", "https://example.com/a", "  http://example.com  ", "ftp://example.com", "mailto:a@b.co", "http://[", "example.com", "//x",
  "09:00", "24:00", "18:00", "UTC", "utc", "America/Argentina/Buenos_Aires", "Mars/Base", "+05:00", "C0123ABC", "U0123ABC", "T0123ABC", "owner/repo", "owner/repo/x", "mine", "project", "secretary",
  "https://www.notion.so/Contracts-0123456789abcdef0123456789abcdef?v=1", "collection://01234567-89ab-cdef-0123-456789abcdef",
  [], [""], ["a"], [1], [null], {}, { a: 1 }, { "10": 1, "2": 2, b: 3 }, { length: 0 },
  repeat("a", 61), repeat("a", 64), repeat("a", 65), repeat("a", 101), repeat("a", 121), repeat("a", 181), repeat("a", 201), repeat("a", 301), repeat("a", 401),
  repeat("a", 501), repeat("a", 513), repeat("a", 1001), repeat("a", 1025), repeat("a", 1201), repeat("a", 2001), repeat("a", 4001), repeat("a", 8001),
  repeat("😀", 50), repeat("😀", 51), repeat("😀", 100), repeat("😀", 101), repeat("ñ", 500),
  fill(UUID, 100), fill(UUID, 101), fill("a", 3), fill("a", 7), fill("a", 8), fill("a", 13), fill("a", 25), fill("a", 31), fill(1, 8),
]

/** Hosts with `xn--` labels that are not valid Punycode, alone and mixed with Unicode, and their neighbours. */
const URLS = [
  "http://xn--a.com", "https://xn--a.com/path?q=1", "HTTP://XN--A.COM", "http://xn--a", "http://a.xn--zzzzzzz.b", "http://xn--.com", "http://user:pw@xn--a.com:8080/x#f",
  "http://xn--a.com:99999", "http://xn--a .com", "http://xn--a%2Ecom", "http://xn%2D%2Da.com", "ftp://xn--a.com", "xn--a.com", "http://xn--a.1", "http://1.2.3.4.xn--a",
  "http://é.xn--a.com", "http://xn--a.é.com", "http://%C3%A9.xn--a.com", "http://ａ.xn--a.com", "http://xn--a。com", "http://xn--ls8h.com", "http://xn--a-ecp.ru", "http://xn--0.com",
  "http://é.com", "http://xn--a@é.com", "http://é.com/xn--a", "http://xn--a.com/é", "http://ex\u00adample.com", "http://xn--nxasmq6b.com", "http://[::1]/",
]

const EXTRA = {
  unions: [
    { kind: ["A"] }, { kind: ["a", "b", "c"] }, { kind: ["A", "b", "c"] }, { kind: ["A", "B"] }, { kind: [1, "A"] }, { revision: "A".repeat(64) }, { revision: "VIRTUAL" },
    { runs: { read: true, ids: [] } }, { runs: { read: true, ids: ["x", UUID, "y"] } }, { runs: { read: false, all: true } }, { runs: { read: true, all: true, id: "x" } },
    { runs: { read: true, ids: [UUID], all: true } }, { runs: { read: 1, ids: [] } },
  ],
  importInput: [{ original: null }, { original: 0 }, { url: "abc" }, { url: "http://" }, { url: "  https://a.b  " }, { text: repeat("a", 100001) }, ...URLS.map(url => ({ url }))],
  searchInput: [{ limit: "101" }, { limit: [] }, { limit: ["5"] }, { limit: null }, { limit: true }, { limit: {} }, { offset: "-1" }, { offset: "1000001" }, { limit: "1.5" }],
  fields: [[{ key: "a", label: "A", type: "text" }, { key: "a", label: "B", type: "number" }], [{ key: "A", label: "A", type: "text" }, { key: "A", label: "B", type: "text" }], fill({ key: "a", label: "A", type: "text" }, 65)],
  linkInput: [{ to_id: UUID }, { to_id: UUID, type: "Bad Type" }],
  profile: [{ daily_turns: 3 }, { start: "10:00", end: "10:00" }, { start: "bad", end: "bad" }, { weekdays: [] }, { weekdays: [0, 7] }, { slack: [{}] }],
  portfolioPolicy: [{ daily_turns: 3 }, { start: "10:00", end: "10:00" }, { notifications: { interrupt_severity: null } }, { notion_contracts: { areas: ["a"] } }, { notion_contracts: { database: "bad" } }, { active: true }],
  fragmentInput: [{ text: repeat("a", 100000) }, { text: repeat("a", 100001) }, { offset_ms: 1.5 }, { offset_ms: -1 }],
  consumptionEvent: [{ breakdown: { model: 1, other: 2 } }, { breakdown: { model: -1 } }, { model: null }],
}

const PERSON = { external_id: "p1", name: "Persona sintética" }
const BASES = {
  unions: [
    { generation: UUID, revision: "a".repeat(40), kind: "word", since: "2026-12-29", runs: { read: false, ids: [UUID] } },
    { generation: "none", revision: "virtual", kind: ["word"], since: "2026-12-29T10:00:00Z", runs: { read: true, all: true, id: UUID } },
  ],
  id: [UUID], kind: ["project"], instant: ["2026-12-29T10:00:00-03:00"], jsonObject: [{ a: [1, { b: null }] }],
  fields: [[{ key: "name", label: " Nombre ", type: "text" }]],
  entityInput: [{ kind: "project", title: "  Proyecto  " }, { kind: "note", title: "t", data: { z: 1, a: 2 }, project_ids: [UUID], allow_duplicate: true, assigned_project_override: "motivo suficiente" }],
  entityPatch: [{ title: "t", data: {}, expected_updated_at: "2026-12-29T10:00:00Z", allow_duplicate: false }],
  linkInput: [{ from_id: UUID, to_id: OTHER, type: "member_of" }],
  participantInput: [PERSON, { ...PERSON, email: "a@b.co", person_id: UUID, identity_verified: true, email_status: "verified", email_source: "s", email_candidates: ["a@b.co"] }],
  fragmentInput: [{ text: "hola" }, { text: "hola", external_id: "e", speaker: "s", start_time: "2026-12-29T10:00:00Z", end_time: "2026-12-29T10:00:00Z", offset_ms: 0, project_ids: [UUID], metadata: {} }],
  importInput: [{ external_id: "1", kind: "note", title: "t" }, { provider: "jira", account: "a", external_id: "1", kind: "issue", title: "t", url: "https://example.com", occurred_at: "2026-12-29T10:00:00Z", timezone: "UTC", text: "x", participants: [PERSON], fragments: [{ text: "f" }], project_ids: [UUID], metadata: { k: 1 }, original: [1], connector_id: UUID }],
  searchInput: [{}, { query: " q ", project_id: UUID, person_id: UUID, unassigned: true, kind: "note", provider: "slack", from: "2026-12-29T10:00:00Z", to: "2026-12-29T10:00:00Z", mode: "text", limit: "10", offset: 5 }],
  recordInput: [{ values: { a: 1 } }, { values: {}, evidence_ids: [UUID], idempotency_key: "k" }],
  ruleInput: [{ collection_id: UUID, name: "n", instructions: "i" }],
  connectorInput: [{ provider: "slack", name: "n" }, { provider: "google", name: "n", config: {}, project_ids: [UUID], enabled: true, interval_minutes: 5 }],
  projectContracts: [{ items: [{ id: UUID, url: "u", title: "t", areas: ["a"], start: "2026-01-01", end: null, extension: null, closed: null, extra: 1 }], verified_at: "2026-12-29T10:00:00Z", status: "verified", extra: 2 }],
  role: ["pm"], textInput: [" hola "],
  watch: [{ connector_id: UUID, channel: "C0123ABC", owner: "U0123ABC", team: "T0123ABC" }],
  profile: [{}, { active: true, delay_minutes: 30, timezone: "UTC", start: "08:00", end: "17:00", weekdays: [1], threshold: 3, night_work: false, keep_awake: true, slack: [], github_repos: ["o/r"], jira_owner: "j", notion_project: "", jira_assignee_scope: "project", style: " s ", repository: "/r", files: ["a"], verify: ["npm test"] }],
  noticeSettings: [{}],
  portfolioPolicy: [{}, { delay_minutes: 5, notifications: {}, notion_contracts: { database: "0123456789abcdef0123456789abcdef", areas: [" a "], area_property: " p " } }],
  consumptionEvent: [{ dedupe_key: "k", hub_session_id: "h", native_session_id: "n", cli_kind: "kiro", model: "m", occurred_at: "2026-12-29T10:00:00.000Z", unit: "credits", input: 0, output: 1.5, cache_write: 0, cache_write_1h: 0, cache_read: 0, credits: 2, context_tokens: null, context_window: 10, context_pct: 5.5, compaction: false, model_calls: 1, breakdown: { model: 1.25, unknown: 0.75 }, source: "acp" }],
}

/** Unions as 1.0.1 writes them inside the inputs of its operations. */
const word = z.string().regex(/^[a-z_]{1,40}$/)
const unions = z.object({
  generation: z.union([memory.id, z.literal("none")]).optional(),
  revision: z.union([z.string().regex(/^[a-f0-9]{40,64}$/i), z.literal("virtual")]).optional(),
  kind: z.union([word, z.array(word).max(2)]).optional(),
  since: z.union([memory.instant, z.iso.date()]).optional(),
  runs: z.union([
    z.object({ read: z.boolean(), ids: z.array(memory.id).min(1).max(2) }).strict(),
    z.object({ read: z.literal(true), all: z.literal(true), id: memory.id.optional() }).strict(),
  ]).optional(),
}).strict()

const schemas = {
  unions,
  id: memory.id, kind: memory.kindSchema, instant: memory.instant, jsonObject: memory.jsonObject, fields: memory.fieldsSchema,
  entityInput: memory.entityInput, entityPatch: memory.entityPatch, linkInput: memory.linkInput, participantInput: memory.participantInput,
  fragmentInput: memory.fragmentInput, importInput: memory.importInput, searchInput: memory.searchInput, recordInput: memory.recordInput,
  ruleInput: memory.ruleInput, connectorInput: memory.connectorInput,
  projectContracts: assistants.projectContracts, role: assistants.role, textInput: assistants.textInput, watch: assistants.watch,
  profile: assistants.profile, noticeSettings: assistants.noticeSettings, portfolioPolicy: assistants.portfolioPolicy,
  consumptionEvent: shared.consumptionEventSchema,
}

/** Every base, with each field (two levels) removed or replaced by each pool value, plus unknown keys and odd roots. */
function* inputs(name) {
  for (const root of [undefined, null, true, 7, "x", [], {}, [1], "a@b"]) yield root
  for (const base of BASES[name]) {
    yield base
    if (!base || typeof base !== "object") { yield* POOL; continue }
    if (Array.isArray(base)) {
      yield* POOL
      for (const key of Object.keys(base[0] ?? {})) {
        yield [{ ...base[0], [key]: undefined }]
        for (const item of POOL) yield [{ ...base[0], [key]: item }]
      }
      continue
    }
    yield { ...base, unknown_one: 1 }
    yield { zz: 1, ...base, "10": 2, "2": 3 }
    for (const key of Object.keys(base)) {
      yield Object.fromEntries(Object.entries(base).filter(([candidate]) => candidate !== key))
      for (const item of POOL) yield { ...base, [key]: item }
      const nested = Array.isArray(base[key]) ? base[key][0] : base[key]
      if (nested && typeof nested === "object") {
        const wrap = value => ({ ...base, [key]: Array.isArray(base[key]) ? [value] : value })
        yield wrap({ ...nested, unknown_two: 1 })
        for (const inner of Object.keys(nested)) for (const item of POOL) yield wrap({ ...nested, [inner]: item })
      }
    }
  }
  const base = BASES[name].find(item => item && typeof item === "object" && !Array.isArray(item)) ?? {}
  for (const extra of EXTRA[name] ?? []) yield Array.isArray(extra) || extra.$fill ? extra : { ...base, ...extra }
  // Several failures at once: issue order and which refinements still run.
  if (BASES[name].some(item => item && typeof item === "object" && !Array.isArray(item))) {
    for (const item of POOL) yield Object.fromEntries(Object.keys(BASES[name].at(-1)).map(key => [key, item]))
  }
}

const stable = text => text.replaceAll(`"timezone":${JSON.stringify(SYSTEM_ZONE)}`, "\"timezone\":\"<system>\"")

function answer(schema, text) {
  const input = text === undefined ? undefined : expand(JSON.parse(text))
  try {
    const result = schema.safeParse(input)
    if (!result.success) return { issues: result.error.issues.map(issue => [issue.code, issue.path.join("."), issue.message]) }
    return { value: JSON.parse(stable(JSON.stringify(result.data ?? null))) }
  } catch {
    return { throws: true }
  }
}

const cases = {}
for (const [name, schema] of Object.entries(schemas)) {
  const seen = new Map()
  for (const input of inputs(name)) {
    const text = input === undefined ? undefined : JSON.stringify(input)
    if (seen.has(text)) continue
    const result = answer(schema, text)
    if ("value" in result) result.value = JSON.stringify(compact(result.value))
    seen.set(text, { ...(text === undefined ? {} : { input: text }), ...result })
  }
  // Out-of-range literals and deep nesting only survive as raw text.
  const deep = `{"a":${"[".repeat(998)}${"]".repeat(998)}}`
  for (const text of [deep, "{\"a\":1e400}", "{\"a\":-1e400}", "{\"a\":[{\"b\":-1e400}]}", "{\"values\":{\"a\":1e400}}", "{\"limit\":1e400}", "{\"external_id\":\"1\",\"kind\":\"note\",\"title\":\"t\",\"original\":1e400}", "1e400", "{\"a\":1.0,\"b\":1e3,\"c\":-0}"]) {
    const result = answer(schema, text)
    if ("value" in result) result.value = JSON.stringify(compact(result.value))
    seen.set(text, { input: text, ...result })
  }
  cases[name] = [...seen.values()]
}

const lines = items => `[\n${items.map(item => JSON.stringify(item)).join(",\n")}\n]`
const table = entries => `{\n${Object.entries(entries).map(([name, items]) => `${JSON.stringify(name)}:${lines(items)}`).join(",\n")}\n}\n`
await writeFile(new URL("schemas.json.gz", import.meta.url), gzipSync(table(cases), { level: 9 }))

const record = (inputs, call) => inputs.map(input => [input, call(input)])
const functions = {}

functions.notionId = record([
  "https://xn--a.notion.so/0123456789abcdef0123456789abcdef", "https://é.xn--a.notion.so/0123456789abcdef0123456789abcdef", "collection://xn--a",
  "", "x", "0123456789abcdef0123456789abcdef", "0123456789ABCDEF0123456789ABCDEF", "01234567-89ab-cdef-0123-456789abcdef", "  Title-0123456789abcdef0123456789abcdef  ",
  "https://www.notion.so/ws/Title-0123456789abcdef0123456789abcdef?v=2", "https://notion.so/0123456789abcdef0123456789abcdef/", "https://a.b.notion.site/0123456789abcdef0123456789abcdef",
  "https://x.notion.com/T-0123456789abcdef0123456789abcdef", "http://notion.so/0123456789abcdef0123456789abcdef", "https://evil.com/0123456789abcdef0123456789abcdef", "https://NOTION.SO/0123456789abcdef0123456789abcdef",
  "collection://01234567-89ab-cdef-0123-456789abcdef", "collection://ABCDEF01-89AB-CDEF-0123-456789ABCDEF", "file://x/0123456789abcdef0123456789abcdef", "https://", "://", "name 0123456789abcdef0123456789abcdef", "x-01234567-89ab-cdef-0123-456789abcdef",
], assistants.notionId)

const NAMES = ["", "Hola Mundo", "  --A__b--  ", "Ünïcödé Ñandú", "İstanbul", "ﬁle №1", "K\u212a", "ΟΔΟΣ", "a".repeat(80), `${"ab_".repeat(30)}`, "read_file", "jira.getIssue", "😀", "x̧"]
functions.slugify = record(NAMES, shared.slugifySegment)
functions.exposedName = NAMES.flatMap(server => NAMES.slice(0, 8).map(tool => [[server, tool], shared.buildExposedName(server, tool)]))
functions.yamlScalar = record(["", "plain", "with: colon # hash", "quote \" and \\ slash", "line\r\nbreak\nmore\ttab", "  padded  ", "\u00a0nbsp\u00a0", "cr\rlone"], shared.yamlScalar)
functions.skillMd = record([
  { slug: "s", display_name: "S", description: "d", body: "\n\nbody\n\n" },
  { slug: "s", display_name: "Display", description: "", body: "" },
  { slug: "s", display_name: "", description: "", body: "a\n\nb" },
], shared.renderSkillMd)
functions.canonicalJson = record([
  "null", "[1,2.5,1e21,1e-7,-0]", "{\"b\":1,\"a\":2,\"A\":3,\"_a\":4,\"10\":5,\"9\":6,\"é\":7,\"e\":8,\"z\":{\"y\":[{\"b\":null,\"a\":true}]}}", "{\"clave\":\"\\ud800 suelto\"}",
], text => shared.canonicalJson(JSON.parse(text)))

const SNAPSHOT = {
  agent_instance_id: UUID, cli_kind: "claude_code", user_id: OTHER, user_email: "parity@example.com", machine_id: UUID, agent_hub_priority: true,
  servers: [{ id: UUID, slug: "fx", display_name: "Fx", transport: "stdio", command: "node", args: ["a"], env: { B: "2", a: "1" }, cwd: "", url: "", headers: {}, secret_refs: {}, auth: "none", tools: [{ id: UUID, name: "echo", exposed_name: "fx_echo", title: "", description: "d", input_schema: { type: "object", properties: { n: { type: "number", maximum: 10 } } }, definition_hash: "h" }] }],
  skills: [{ id: UUID, slug: "s", display_name: "S", description: "", body: "b", version: 3, content_hash: "h", source: "external", source_path: "/p" }],
  denied: [{ resource_type: "mcp_tool", resource_id: UUID, slug: "fx", exposed: "fx_fail", source: "user", detail: "" }],
}
functions.snapshotHash = [[SNAPSHOT, shared.snapshotHash(SNAPSHOT)]]

functions.frontmatter = record([
  "", "no frontmatter", "---\nname: a\ndescription: b\n---\nbody", "\ufeff---\r\nname: \"q \\\"x\\\" \\\\ y\"\r\ndescription: 'it''s'\r\n---\r\n\r\nbody\r\n",
  "---\ndescription: >-\n  line one\n  line two\n\n  line three\nname: n\n---", "---\ndescription: |\n  a\n    b\nother: 1\n---   \nrest",
  "---\ndescription: first\n  second\n  third\nempty:\n  child: 1\n---\n", "---\nbad line\n: x\nk:v\nk: w\n\"q\": 1\n---\nz", "---\nname: a\n", "---\n\n---\n", "---\nname: \"\n---\n", "---\nname: a\u2028b\n---\n",
  "---\nk: >+\n---\n", "text\n---\nname: a\n---\n",
], shared.parseFrontmatter)

functions.classifyTool = [["read", undefined], ["mcp__hub__search", undefined], ["mcp__hub.search", undefined], ["mcp__x__y", undefined], ["y", "hub"], ["y", "other"], ["y", ""]]
  .map(([name, server]) => [[name, server ?? null], shared.classifyTool(name, server)])

const turn = (extra = {}, usage = {}) => ({ sessionUpdate: "session_info_update", _meta: { kiro: { kind: "turn_completion", promptTurnSummaries: [{ usage: 0.7, unit: "credit", usedTools: ["read", "mcp__hub__search", "mcp__x__y"], ...usage }], ...extra } } })
const categories = { kiroInstructions: { chars: 1000 }, toolSpecs: { chars: 333 }, mcpTools: {}, memory: { chars: 7 }, attachedFiles: { chars: 11 }, other: { chars: 13 }, toolIO: { inputChars: 101, outputChars: 57 }, history: { userChars: 29, assistantChars: 31, thinkingChars: 37, compactionSummaryChars: 41 } }
const breakdown = { modelCalls: 3, window: { usagePercentage: 12.5, sizeTokens: 200000 }, compacted: true, categories }
functions.kiro = record([
  null, {}, { sessionUpdate: "agent_message_chunk" }, { sessionUpdate: "session_info_update" }, { sessionUpdate: "session_info_update", _meta: {} }, { sessionUpdate: "session_info_update", _meta: { kiro: 1 } },
  { sessionUpdate: "session_info_update", _meta: { kiro: { kind: "context_usage", usagePercentage: 3 } } }, { sessionUpdate: "session_info_update", _meta: { kiro: { kind: "context_usage", contextUsage: { usagePercentage: 4 }, usagePercentage: 3 } } },
  { sessionUpdate: "session_info_update", _meta: { kiro: { kind: "context_usage" } } }, { sessionUpdate: "session_info_update", _meta: { kiro: { kind: "context_usage", usagePercentage: -1 } } },
  { sessionUpdate: "session_info_update", _meta: { kiro: { kind: "other" } } }, { sessionUpdate: "session_info_update", _meta: { kiro: { promptTurnSummaries: [] } } },
  turn(), turn({ contextBreakdown: breakdown, requestIds: ["r1", "r2"] }), turn({ contextBreakdown: { ...breakdown, categories: { toolIO: { inputChars: 10 } } }, turnId: "t1" }, { usedTools: [] }),
  turn({ contextBreakdown: { window: { sizeTokens: 1 }, categories: {} }, executionId: "e1" }), turn({ requestIds: [] }, { unit: "x", unitPlural: "credits" }), turn({}, { unit: "token" }), turn({}, { usage: undefined }), turn({}, { usage: -1 }), turn({}, { usage: 0 }),
  turn({ requestIds: ["x".repeat(400)] }),
], update => shared.parseKiroSessionInfo(update, { hub_session_id: "h", native_session_id: "n", seq: 4, at: "2026-12-29T10:00:00.000Z", lastContextPct: 9 }))

const TOOLS = ["context", "run_report", "schedule_create", "getJiraIssue", "JIRA_ADD_COMMENT", "slack_send_message", "auth_test", "delete"]
const ENDPOINTS = [null, ["http", "https://mcp.atlassian.com/v1"], ["http", "https://x.ATLASSIAN.net/"], ["http", "http://mcp.atlassian.com/"], ["stdio", "https://mcp.atlassian.com/"], ["http", "https://slack.com/x"], ["http", "https://evilslack.com/"], ["http", "https://slack.com.evil.io/"], ["http", "not a url"], ["http", "https://xn--a.atlassian.com/"], ["http", "https://é.xn--a.atlassian.com/"]]
functions.profiles = ["hub_run_action", "hub_effects"].flatMap(kind => [true, false].flatMap(isMemory => TOOLS.flatMap(tool => ENDPOINTS.map(endpoint => [
  [kind, isMemory, tool, endpoint], shared.profileAllowsTool(kind, { memory: isMemory, tool, ...(endpoint ? { endpoint: { transport: endpoint[0], url: endpoint[1] } } : {}) }),
]))))

const localPath = (platform, path) => {
  const real = process.platform
  Object.defineProperty(process, "platform", { value: platform })
  try { return memory.localPath(path, "ruta") } catch { return null } finally { Object.defineProperty(process, "platform", { value: real }) }
}
const PATHS = ["", "/", "/a/b", "a/b", "./a", "C:\\a", "c:/a", "C:a", "\\a", "\\\\server\\share", "\\\\server", "//server/share", "/c", "/c/", "/c/Users/x", "/mnt/c/Users/x", "/mnt/cc/x", "/mnt/c", "/cc/x", "1:\\a", "/c/a\nb"]
functions.localPath = ["darwin", "win32"].flatMap(platform => PATHS.map(path => [[platform, path], localPath(platform, path)]))

functions.priority = [[true, true], [true, false], [false, true]].map(([enabled, full]) => [[enabled, full], shared.agentHubPriorityContext(enabled, full)])
await writeFile(new URL("functions.json", import.meta.url), table(functions))

const operations = [...new Set([...modules.appModules.flatMap(module => [...module.operations, ...module.operationPrefixes.flatMap(prefix => [`${prefix}x`, prefix])]), "unknown", "", "team_join", "chat_interhub_join", "shared_status", "schedule_list", "project_automation_status"])]
const prefixes = modules.appModules.flatMap(module => [...module.routes, ...module.destinations, ...Object.keys(module.routeRequires ?? {})])
const paths = [...new Set([...prefixes.flatMap(prefix => [prefix, `${prefix}/`, `${prefix}/x/:id`, `${prefix}x`]), "/", "/health", "/api/modules", "/api/memory/projects/:id", "/api/memory/projects/:id/automation", "/api/memory/schedules/runs/:runId", "/api/memory/chat/native", ...["", "/login", "/cancel", "/code"].map(action => `/api/memory/teams/claude-session${action}`)])]
const jobs = [...new Set([...modules.appModules.flatMap(module => module.jobs), "unknown"])]
const moduleCases = {
  definitions: modules.appModules,
  contractTracking: modules.contractTrackingModules,
  operations: record(operations, modules.operationModules),
  routes: record(paths, modules.routeModules),
  destinations: record(paths, path => modules.destinationModule(path) ?? null),
  jobs: record(jobs, kind => [modules.jobOwner(kind) ?? null, modules.jobModules(kind)]),
}
await writeFile(new URL("modules.json", import.meta.url), `${JSON.stringify(moduleCases)}\n`)
console.log(Object.entries(cases).map(([name, items]) => `${name}:${items.length}`).join(" "))
console.log(Object.entries(functions).map(([name, items]) => `${name}:${items.length}`).join(" "), `operations:${operations.length} routes:${paths.length}`)
