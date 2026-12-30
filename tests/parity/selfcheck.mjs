import { ACCEPTED } from "./accepted.mjs"
import { backupMask, difference, Normalizer, runWindow, SURROGATE_PROBE, unorderedEvidence } from "./lib.mjs"
import { storedZip, zipEntries } from "./payload.mjs"
import { background } from "./cases/assistants.mjs"
import { byShape, cell } from "./state.mjs"

const UUIDS = ["0a1b2c3d-1111-4222-8333-444455556666", "9f8e7d6c-1111-4222-8333-444455556666"]
const HEX = "a".repeat(64)
const zipOf = body => storedZip([{ name: "a.txt", mode: "100644", content: body }])
const at = offset => new Date(Date.now() + offset).toISOString()

const value = (field, item) => new Normalizer({ root: "/sandbox/x", port: 4000 }).value({ [field]: item })
const text = item => new Normalizer({ root: "/sandbox/x", port: 4000 }).value(item)
/** Two references to identifiers, to show that an alias keeps which one repeats. */
const pair = (a, b) => text([a, b])

const launched = item => new Normalizer({ launcher: { runtime: "/n/node", entry: "/r/dist/cli.js" } }).value(item)

/** For each normalization: two inputs that must still differ after it, one for a type or value change. */
function probes() {
  const config = { root: "/sandbox/x", port: 4000 }
  return [
    ["sandbox root", text("/sandbox/x/a"), text("/sandbox/y/a")],
    ["port as number", value("port", 4000), value("port", "4000")],
    ["port in an address", text("http://127.0.0.1:4000/a"), text("http://127.0.0.1:4001/a")],
    ["daemon token", pair("ahd_aaaaaaaaaaaaaaaaaaaa", "ahd_aaaaaaaaaaaaaaaaaaaa"), pair("ahd_aaaaaaaaaaaaaaaaaaaa", "ahd_bbbbbbbbbbbbbbbbbbbb")],
    ["uuid repetition", pair(UUIDS[0], UUIDS[0]), pair(UUIDS[0], UUIDS[1])],
    ["native session repetition", pair(`native:${HEX}`, `native:${HEX}`), pair(`native:${HEX}`, `native:${"b".repeat(64)}`)],
    ["native session form", text(`native:${HEX}`), text("native:other")],
    ["uuid case", text(UUIDS[0]), text(UUIDS[0].toUpperCase())],
    ["instant three hours off", value("created_at", at(0)), value("created_at", at(-3 * 3_600_000))],
    ["fixed instant shifted by a second", value("occurred_at", "2026-03-02T15:00:00.000Z"), value("occurred_at", "2026-03-02T15:00:01.000Z")],
    ["instant format", value("created_at", at(0)), value("created_at", at(0).replace("T", " "))],
    ["next run five hours off", value("next_run_at", at(86_400_000)), value("next_run_at", at(104_400_000))],
    ["relative field beyond tolerance", value("archive_due_at", at(86_400_000)), value("archive_due_at", at(86_460_000))],
    ["epoch milliseconds off", value("created_at", Date.now()), value("created_at", Date.now() - 3_600_000)],
    ["epoch milliseconds as text", value("created_at", Date.now()), value("created_at", String(Date.now()))],
    ["duration as text", value("duration_ms", 5), value("duration_ms", "5")],
    ["negative duration", value("duration_ms", 5), value("duration_ms", -1)],
    ["pid type", value("pid", 1234), value("pid", "1234")],
    ["public key type", value("public_key", "1234"), value("public_key", 1234)],
    ["snapshot hash type", value("content_hash", HEX), value("content_hash", 7)],
    ["snapshot hash form", value("content_hash", HEX), value("content_hash", `x${HEX.slice(0, 8)}`)],
    ["guidance version form", value("guidance_version", HEX.slice(0, 16)), value("guidance_version", "none")],
    ["session key form", value("session_key", "0".repeat(36)), value("session_key", "")],
    ["secret form", value("invitation", "a".repeat(43)), value("invitation", "none")],
    ["join code shape", value("code", "a".repeat(43)), value("code", "invalid_code")],
    ["key id shape", value("id", HEX), value("id", `x${HEX.slice(0, 8)}`)],
    ["backup size type", backupMask({ counts_bytes: 10 }), backupMask({ counts_bytes: "10" })],
    ["backup size zero", backupMask({ total_bytes: 10 }), backupMask({ total_bytes: 0 })],
    ["backup digest form", backupMask({ sha256: HEX }), backupMask({ sha256: "abc" })],
    ["backup row count type", backupMask({ interhub_events: 5 }), backupMask({ interhub_events: "5" })],
    ["backup other count", backupMask({ entities: 5 }), backupMask({ entities: 6 })],
    ["evidence content", unorderedEvidence({ evidence: [{ title: "a", text: "1" }] }), unorderedEvidence({ evidence: [{ title: "a", text: "2" }] })],
    ["assistant timer field type", background({ last_scan: null }), background({ last_scan: 5 })],
    ["JSON text layout", text(JSON.stringify({ a: 1 })), text(JSON.stringify({ a: 1 }, null, 4))],
    ["JSON text value type", text("{\"a\":1}"), text("{\"a\":\"1\"}")],
    ["opaque column length", cell(new Normalizer(config), "key_hash", HEX), cell(new Normalizer(config), "key_hash", HEX.slice(0, 32))],
    ["opaque column type", cell(new Normalizer(config), "token", HEX), cell(new Normalizer(config), "token", null)],
    ["password hash parameters", cell(new Normalizer(config), "password_hash", "$argon2id$v=19$m=19456,t=2,p=1$aaaaaaaaaaaaaaaaaaaaaa$bbbbbbbbbbbbbbbbbbbbbbbb"), cell(new Normalizer(config), "password_hash", "$argon2id$v=19$m=1,t=1,p=1$aaaaaaaaaaaaaaaaaaaaaa$bbbbbbbbbbbbbbbbbbbbbbbb")],
    ["rows ordered by shape keep repeats", byShape([{ a: 1 }, { a: 1 }]), byShape([{ a: 1 }, { a: 2 }])],
    ["surrogate probe", text(SURROGATE_PROBE), text("parity ? probe")],
    ["other lone surrogate", text("other \ud83d"), text("other \ufffd")],
    ["argument after the launcher", launched(["/r/dist/cli.js", "gateway", "--agent", "a"]), launched(["/r/dist/cli.js", "gateway", "--agent", "b"])],
    ["argument after the launcher line", launched("'/n/node' '/r/dist/cli.js' memory-hook"), launched("'/n/node' '/r/dist/cli.js' gateway")],
    ["another entry script", launched(["/r/dist/cli.js", "gateway"]), launched(["/other/cli.js", "gateway"])],
    ["longer entry path", launched("/n/node /r/dist/cli.js"), launched("/n/node /r/dist/cli.json")],
    ["zip entry content", zipEntries(zipOf("one")), zipEntries(zipOf("two"))],
  ]
}

/** Names of the normalizations that hide the change of their probe, and of accepted entries that allow too much. */
export function normalizationFailures() {
  const window = runWindow()
  const hidden = probes().filter(([, left, right]) => difference(left, right, window) === null).map(([name]) => name)
  const other = { status: 200, body: { result: { isError: true, content: [{ text: "another error" }] } } }
  return [...hidden, ...ACCEPTED.filter(entry => entry.holds(other, other)).map(entry => entry.step)]
}
