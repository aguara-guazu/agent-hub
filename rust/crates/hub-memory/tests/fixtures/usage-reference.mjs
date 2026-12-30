// Tells quotas and consumption at random to 1.0.3 and prints each step with its answer. argv: folder, seed, steps.
// It leaves in the folder the memory as it was before the first one.
import { copyFileSync } from "node:fs"
import { join } from "node:path"
import { pathToFileURL } from "node:url"

const load = (path) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${path}`).href)
const { MemoryDatabase } = await load("database.js")
const { MemoryError, parse } = await load("contracts.js")
const { UsageQuotas, isRestored } = await load("agents/usage-quotas.js")
const { ConsumptionStore } = await load("agents/usage-consumption/store.js")
const { summary, series, fillSeries, agentDetail, agentFacts } = await load("agents/usage-consumption/query.js")
const { teamSessionIds } = await load("agents/usage-consumption/scope.js")
const { PRICES } = await load("agents/usage-consumption/prices.js")
const { consumptionEventSchema } = await import(pathToFileURL(`${process.env.REPOSITORY}/packages/shared/dist/index.js`).href)

const [folder, seed, steps] = [process.argv[2], Number(process.argv[3]), Number(process.argv[4])]
let state = seed >>> 0
const random = () => { state = (state + 0x6d2b79f5) >>> 0; let t = state; t = Math.imul(t ^ (t >>> 15), t | 1); t ^= t + Math.imul(t ^ (t >>> 7), t | 61); return ((t ^ (t >>> 14)) >>> 0) / 4294967296 }
const below = (n) => Math.floor(random() * n)
const one = (items) => items[below(items.length)]
const often = (p) => random() < p
const maybe = (p, key, value) => (often(p) ? { [key]: value() } : {})

const file = join(folder, "reference.sqlite")
let db = new MemoryDatabase(file)
await db.migrate()
const CLIS = ["claude_code", "codex_cli", "kiro"]
const insert = (table, row) => db.query(`INSERT INTO ${table}(${Object.keys(row)}) VALUES(${Object.keys(row).map((_, i) => `$${i + 1}`)})`, Object.values(row))
const HOUR = 3_600_000
let now = Date.parse("2026-12-10T10:20:30.400Z")
const at = (ms) => new Date(ms).toISOString()
for (const n of [1, 2]) await insert("entities", { id: `p${n}`, kind: "project", title: `Proyecto ${n}` })
for (const [n, project] of [[1, "p1"], [2, "p2"], [3, null]]) await insert("chat_channels", { id: `c${n}`, project_id: project, scope_key: `k${n}`, name: `Canal ${n}` })
const sessions = []
for (let n = 0; n < 9; n++) {
  const cli = n === 8 ? "hub" : CLIS[n % 3]
  sessions.push({ id: `s${n}`, cli })
  await insert("chat_sessions", { id: `s${n}`, agent_id: `a${n}`, native_id: `n${n}`, key_hash: `h${n}`, label: `Sesión ${"éabñzYcCe"[n]}`, nickname: n % 4 === 1 ? `Ñandú ${n}` : null, cli_kind: cli, channel_id: `c${1 + (n % 3)}`,
    event_at: at(now), last_seen_at: at(now - n * 20 * HOUR), activity_at: at(now - n * 30 * HOUR) })
  if (n < 7) await db.query("INSERT INTO usage_session_links(hub_session_id,cli_kind,native_session_id,source) VALUES($1,$2,$3,'hook')", [`s${n}`, cli, `n${n}`])
}
await db.query("UPDATE chat_channels SET leader_id='s0' WHERE id='c1'")
await insert("chat_threads", { id: "t1", channel_id: "c2", title: "Hilo", created_by: "s1" })
await insert("chat_team_plans", { id: "plan", master_channel_id: "c2", root_thread_id: "t1", created_by: "s1", objective: "o", parent: "{}", base_revision: "", plan: "{}", digest: "d", state: "launched" })
await insert("chat_team_members", { id: "m1", team_id: "plan", ordinal: 1, worktree_name: "w", cli: "kiro", model: "m", role: "r", task: "t", prompt: "p", state: "joined", session_id: "s2", channel_id: "c3" })
await db.close()
copyFileSync(file, join(folder, "ours.sqlite"))
db = new MemoryDatabase(file)
await db.migrate()

const quotas = new UsageQuotas(db, () => at(now)), store = new ConsumptionStore(db)
const attempt = async (work) => {
  try { return JSON.parse(JSON.stringify((await work()) ?? null)) } catch (error) {
    if (error instanceof MemoryError) return { refused: [error.statusCode, error.message] }
    throw error
  }
}
const provider = { claude_code: "anthropic", codex_cli: "openai", kiro: "kiro" }
const bindings = new Map()
const states = ["available", "low", "exhausted", "cooldown", "unknown"], models = ["m1", "m2", "m3"]
const amount = () => one([0, 5, 50, 90, 91, 95, 99.5, 100, 120, 0.1])
const observation = (binding) => {
  const observed = now - one([0, 0, 0, 1000, 60_000, -60_000, -130_000, 2 * HOUR]), lasts = one([HOUR, HOUR, 5 * HOUR, 24 * HOUR, 24 * HOUR, 60_000, 25 * HOUR, 0])
  const date = (ms) => (often(0.1) ? at(ms).replace("Z", "+00:00") : at(ms))
  const ids = ["five_hour", "weekly", "opus"].slice(0, below(4))
  if (often(0.03) && ids.length) ids.push(ids[0])
  return {
    cli: often(0.02) ? "kiro" : binding.cli, provider: binding.provider, ...(binding.account_ref ? { account_ref: binding.account_ref } : {}), pool_id: one(["main", "main", "extra"]),
    ...maybe(0.3, "model_scope", () => one(["all", "listed", "unknown"])), ...maybe(0.25, "model_ids", () => models.slice(0, below(3))),
    observed_at: date(observed), expires_at: date(observed + lasts), source: { kind: "native", adapter: "x", ...maybe(0.2, "reference", () => "ref") },
    windows: ids.map((id) => ({ id, unit: one(["percent", "percent", "credits", "tokens", "unknown"]), ...maybe(0.7, "used", amount), ...maybe(0.4, "limit", () => one([0, 100, 100, 1000])), ...maybe(0.3, "remaining", amount),
      ...maybe(0.6, "resets_at", () => date(now + one([-HOUR, 60_000, HOUR, 5 * HOUR]))), ...maybe(0.2, "duration_minutes", () => one([300, 0.5, 0])), ...maybe(0.2, "status", () => one(states)) })),
    ...maybe(0.5, "complete", () => often(0.8)), ...maybe(0.25, "status", () => one(states)), ...maybe(0.2, "reason", () => one(["porque sí", ""])),
  }
}
let last
const quota = async () => {
  const kind = one(["bind", "observe", "observe", "observe", "observe", "observe", "again", "program", "program", "stopped"])
  const cli = one(CLIS), id = one([`a-${cli}`, `a-${cli}`, `b-${cli}`])
  if (kind === "bind" || !bindings.has(id)) {
    const input = { binding_id: id, cli, provider: provider[cli], ...maybe(0.6, "account_ref", () => one(["uno", "uno", "dos"])), sample_started_at: at(now - one([0, 0, 0, 1000, HOUR, -130_000])) }
    const answer = await attempt(() => quotas.bind(input))
    if (!answer.refused) bindings.set(id, answer)
    return [["bind", now, input], answer]
  }
  if (kind === "program") { const model = one([null, "m1", "m3"]); return [["program", now, cli, model], await attempt(() => quotas.forCli(cli, model ?? undefined))] }
  if (kind === "stopped") { const model = one(models), when = now - below(8) * HOUR; return [["stopped", now, cli, model, when], await attempt(async () => (await quotas.exhaustedAt(cli, model, at(when)))?.pool_key)] }
  let binding = bindings.get(id)
  if (often(0.03)) binding = { ...binding, binding_version: binding.binding_version + 1 }
  const seen = kind === "again" && last ? structuredClone(last[0]) : observation(binding)
  if (kind === "again" && last) binding = last[1]
  if (kind === "again" && often(0.3)) seen.reason = "otra"
  last = [structuredClone(seen), binding]
  const answer = await attempt(() => quotas.ingest(seen, binding))
  return [["observe", now, last[0], binding], answer.refused ? answer : { ...answer, restores: answer.transitions.map((moved) => isRestored(moved).restored) }]
}
const RANGES = ["1h", "12h", "24h", "48h", "7d", "30d", "90d", "1y", "3y"]
const names = [...PRICES.map(({ model }) => model), "other", "", null]
let keys = 0
const event = (cli) => {
  const { id } = one(often(0.98) ? sessions.filter((session) => session.cli === cli && Number(session.id[1]) < 7) : sessions), credits = cli === "kiro", tokens = () => (credits ? 0 : one([0, 0, 1, 17, 1234, 98_765, 250_000]))
  const cache_write = tokens(), breakdown = {}
  for (const origin of ["model", "person", "cli_tools", "mcp_tools", "hub_tools", "fixed", "compaction", "unknown"]) if (often(0.3)) breakdown[origin] = one([0, 1, 3, 1000, 0.25])
  return {
    dedupe_key: often(0.1) && keys ? `k${below(keys)}` : `k${keys++}`, hub_session_id: id, native_session_id: `n${id.slice(1)}`, cli_kind: cli, model: one(names),
    occurred_at: at(now - one([0, 1, 5, 23, 47, 24 * 6, 24 * 29, 24 * 80, 24 * 200, 24 * 364, 24 * 900, 24 * 1100]) * HOUR - below(HOUR)), unit: credits ? "credits" : "tokens",
    input: tokens(), output: tokens(), cache_write, cache_write_1h: often(0.4) ? Math.floor(cache_write / 3) : 0, cache_read: tokens(), credits: credits ? one([0, 0.07, 1.5, 12]) : 0,
    context_tokens: often(0.7) ? one([10, 90_000, 150_000, 300_000]) : null, context_window: often(0.2) ? one([0, 200_000]) : null, context_pct: often(0.2) ? one([12.5, 80]) : null,
    compaction: often(0.1), model_calls: below(5), breakdown, source: one(["file", "acp"]),
  }
}
const scope = () => ({ range: one(RANGES), sessionIds: often(0.4) ? sessions.filter(() => often(0.4)).map(({ id }) => id) : null, projectId: often(0.3) ? one(["p1", "p2", "p3"]) : null })
const consumption = async () => {
  const kind = one(["used", "used", "used", "links", "summary", "summary", "series", "series", "detail", "detail", "prune", "team"]), cli = one(CLIS)
  if (kind === "used") {
    const events = Array.from({ length: one([1, 3, 10, often(0.1) ? 400 : 2]) }, () => event(cli)).map((used) => parse(consumptionEventSchema, used))
    const cursor = often(0.3) ? { hub_session_id: `s${below(7)}`, native_session_id: `n${below(7)}`, file_path: one([null, "/a/b"]), file_offset: below(1000), scan_state: one([null, { a: [1, "x"] }, 7]) } : undefined
    return [["used", cli, events, cursor ?? null], await attempt(() => store.ingest(events, cli, cursor))]
  }
  if (kind === "links") return [["links", cli], await attempt(() => store.links(cli))]
  if (kind === "prune") { if (!often(0.2)) return consumption(); return [["prune", now], await attempt(() => store.prune(new Date(now)))] }
  if (kind === "team") { const { id } = one(sessions); return [["team", id], await attempt(async () => (await teamSessionIds(db, id))?.sort())] }
  const when = new Date(now)
  if (kind === "detail") {
    const { id } = one(sessions), range = one(RANGES)
    return [["detail", now, id, range], await attempt(async () => ({ ...(await agentDetail(db, id, range, when)), ...(await agentFacts(db, id, range, when)) }))]
  }
  const input = scope()
  if (kind === "summary") { const group = one(["agent", "agent", "cli", "origin"]); return [["summary", now, input, group], await attempt(() => summary(db, { ...input, group, now: when }))] }
  const tz = one([0, -180, 330, 840, -840]), only = one([null, ...CLIS])
  const bars = await series(db, { ...input, now: when, tzOffsetMinutes: tz, ...(only ? { cli: only } : {}) })
  const filled = (unit, key) => fillSeries(input.range, bars.filter((bar) => bar.unit === unit).map((bar) => ({ bucket: bar.bucket, total: bar[key] })), when, tz)
  return [["series", now, input, only, tz], JSON.parse(JSON.stringify({ bars, tokens: filled("tokens", "total"), credits: filled("credits", "total"), cost: filled("tokens", "cost_usd") }))]
}
const done = []
for (let n = 0; n < steps; n++) {
  if (often(0.3)) now += one([1, 1000, 60_000, HOUR, 6 * HOUR, often(0.05) ? 24 * 70 * HOUR : 0])
  done.push(await (often(0.6) ? quota() : consumption()))
}
await db.close()
process.stdout.write(JSON.stringify(done), () => process.exit(0))
