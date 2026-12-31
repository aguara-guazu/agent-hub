// The frames of each sequence through the `InterhubTransport` of 1.0.2, over an in-memory log.
// Prints the sequences and what the reference did at every step.
import { randomUUID } from "node:crypto"
import { pathToFileURL } from "node:url"

const dist = (file) => import(pathToFileURL(`${process.env.REPOSITORY}/packages/memory/dist/${file}`).href)
const C = await dist("sharing/crypto.js")
const { InterhubTransport } = await dist("interhub/transport.js")
const { InterhubNetwork } = await dist("interhub/network.js")
const [A, B, X, L, U] = await Promise.all(["A", "B", "Removed", "Local", "Unknown"].map((name) => C.identity(undefined, name)))
const pub = C.publicIdentity
const CH = randomUUID()
const members = [{ identity: pub(A) }, { identity: pub(B) }, { identity: pub(L) }, { identity: pub(X), removed: true }]

let seed = Number(process.argv[2] ?? 1)
const random = (n) => (seed = (seed * 48271) % 2147483647) % n
const pick = (list) => list[random(list.length)]

const event = (who = A, over = {}, broken = false) => {
  const unsigned = { version: 1, id: randomUUID(), channel_id: CH, origin_hub_id: who.id, origin_peer_public_key: who.signing, origin_agent_id: null, kind: "message", occurred_at: new Date().toISOString(), payload: { type: "m" }, ...over }
  return { ...unsigned, signature: C.signature(broken ? { ...unsigned, id: "z" } : unsigned, who) }
}
const have = (last, positions) => ({ type: "ih_have", channel_id: CH, last, ...(positions ? { positions } : {}) })
const page = (events, cursor, last) => ({ type: "ih_page", channel_id: CH, cursor, last, events })
const pull = (after) => ({ type: "ih_pull", channel_id: CH, after })
const a = Array.from({ length: 8 }, (_, index) => event(A, index % 2 ? { origin_seq: index } : {}))
const at = (seq, envelope = a[seq - 1]) => ({ seq, envelope })
const future = () => new Date(Date.now() + 6e5).toISOString()

const sequences = {
  "two pages": [have(4), page([at(1), at(2)], 2, 4), page([at(3), at(4)], 4, 4)],
  "bad signature in the middle": [have(3), page([at(1), at(2, event(A, {}, true)), at(3)], 3, 3), have(3)],
  "event of a removed hub": [have(3), page([at(1), at(2, event(X)), at(3)], 3, 3), have(3)],
  "event dated ten minutes ahead": [have(3), page([at(1), at(2, event(A, { occurred_at: future() })), at(3)], 3, 3), have(3)],
  "event of a future kind": [have(3), page([at(1), at(2, event(A, { kind: "new" })), at(3)], 3, 3), have(3)],
  "new notice while downloading": [have(2), have(3), page([at(1), at(2)], 2, 3), page([at(3)], 3, 3)],
  "new notice, doubled answer": [have(2), have(3), page([at(1), at(2), at(3)], 3, 3), page([at(1), at(2), at(3)], 3, 3)],
  "page not requested": [page([at(1)], 1, 1)],
  "empty page after access is removed": [have(2), page([], 0, 0), have(2)],
  "cursor advances without events": [have(3), page([at(1)], 3, 3)],
  "restored peer with a lower head": [have(5), page([at(1), at(2), at(3)], 3, 5), page([], 3, 2), have(2)],
  "exchange while downloading": [have(2), "exchange", have(2), page([at(1), at(2)], 2, 2), "tick"],
  "exchange before the first of several pages": [have(6), "exchange", page([at(1), at(2)], 2, 6), page([at(3), at(4)], 4, 6), page([at(5), at(6)], 6, 6)],
  "restore before the first of several pages": [have(4), "reset", "exchange", page([at(1), at(2)], 2, 4), page([at(1), at(2)], 2, 4), page([at(3), at(4)], 4, 4)],
  "exchange forgets what the peer said": [have(3), page([at(1)], 1, 3), "exchange", "tick", page([at(2), at(3)], 3, 3)],
  "cursors emptied after a restore": [have(2), page([at(1), at(2)], 2, 2), "exchange", have(2), "reset", "exchange", have(2), page([at(1), at(2)], 2, 2)],
  "exchange announces the same head again": ["announce", "announce", "exchange", "announce"],
  "a page that begins before the cursor": [have(2), page([at(1), at(2)], 2, 2), have(4), page([at(1), at(2), at(3), at(4)], 4, 4), have(4)],
  "a request repeated after the log grew": [have(2), page([at(1), at(2)], 2, 2), pull(0), have(4), page([at(3), at(4)], 4, 4), pull(0), pull(2), pull(0)],
  "history of a removed hub for a newcomer": [have(5), page([at(1, event(X)), at(2), at(3, event(X)), at(4, event(B)), at(5, event(X))], 5, 5), "reconnect", have(5)],
}

const pool = [...a, event(B), event(B), event(X), event(U), event(A, {}, true), event(A, { occurred_at: future() }), event(A, { kind: "new" }), { id: 7 }, "text"]
const positionsOf = (rows) => {
  const groups = new Map()
  for (const row of rows) groups.set(row.origin_hub_id, [...(groups.get(row.origin_hub_id) ?? []), row.id])
  return [...groups].map(([signer, ids]) => ({ signer, count: ids.length, head: [...ids].sort().at(-1), origin_seq: null, hash: C.digest([...ids].sort()) }))
}
const operation = () => {
  const head = random(9)
  switch (random(12)) {
    case 0: case 1: return have(head)
    case 2: return have(head, positionsOf(Array.from({ length: random(3) }, () => pick(a))))
    case 3: case 4: case 5: {
      let seq = random(3)
      const events = Array.from({ length: random(5) }, () => ({ seq: (seq += random(4) === 0 ? 0 : 1 + random(2)), envelope: pick(pool) }))
      return page(events, random(3) === 0 ? random(12) : seq, random(12))
    }
    case 6: return pull(random(6))
    case 7: return "announce"
    case 8: return "tick"
    case 9: return "exchange"
    case 10: return "reset"
    default: return "reconnect"
  }
}
const cases = Object.entries(sequences).map(([name, steps]) => ({ name, positions: false, local: [], voided: [], steps }))
for (let index = 0; index < 400; index++) {
  const local = Array.from({ length: random(4) }, (_, row) => ({ seq: 1 + row * 2, envelope: pick([...a, event(L)]) }))
  cases.push({ name: `random ${index}`, positions: random(2) === 0, local, voided: [1 + random(6)], steps: Array.from({ length: 4 + random(10) }, operation) })
}

// The accepted differences from 1.0.x: the page of a request made before `resetCursors` is applied
// and moves no cursor, and a page after an `exchange` does not spare the next `ih_have` the
// comparison of positions. A page that begins before the cursor is not lost from there on, and a
// repeated request gets no more than the first time.
function fromTheCursor(T, peer, step) {
  let cursor = T.cursors.get(`${peer.identity.id}:${step.channel_id}`) ?? 0
  return { ...step, events: step.events.filter((event) => event.seq > cursor && ((cursor = event.seq), true)) }
}

async function stalePage(T, peer, step) {
  const channel = step.channel_id, key = `${peer.identity.id}:${channel}`
  const cursor = T.cursors.get(key)
  T.pull = async () => {}
  try {
    await T.frame(peer, structuredClone(step), JSON.stringify(step).length)
  } finally {
    delete T.pull
    if (cursor === undefined) T.cursors.delete(key)
    else T.cursors.set(key, cursor)
  }
  await T.pull(peer, channel)
}

async function reference({ positions, local, voided, steps }, corrected) {
  const T = Object.create(InterhubTransport.prototype)
  const N = Object.create(InterhubNetwork.prototype)
  const log = structuredClone(local)
  const stored = []
  let sent = []
  const last = () => log.reduce((head, row) => Math.max(head, row.seq), 0)
  const db = { query: async (query, values) => {
    if (query.includes("interhub_members")) return members.filter((member) => member.identity.id === values[1]).map((member) => ({ peer_identity: JSON.stringify(member.identity), removed_at: member.removed ? "2026-01-01" : null }))
    if (query.includes("p2p_voided")) return voided.includes(values[1]) ? [{ seq: values[1] }] : []
    if (query.includes("AS signer")) return log.map((row) => ({ id: row.envelope.id, signer: row.envelope.origin_hub_id, origin_seq: row.envelope.origin_seq ?? null })).sort((x, y) => (x.signer < y.signer ? -1 : x.signer > y.signer ? 1 : x.id < y.id ? -1 : 1))
    if (query.includes("SELECT seq,origin_hub_id,envelope")) return log.filter((row) => row.seq > values[1]).slice(0, values[2])
    return []
  } }
  N.store = { db }
  N.localIdentity = async () => pub(L)
  N.isMember = async (_, hub) => members.some((member) => member.identity.id === hub && !member.removed)
  N.authorize = async (envelope) => ({ kind: "chat", envelope })
  N.lastSeq = async () => last()
  N.memberChannels = async () => [{ channel_id: CH }]
  N.receiveEnvelope = async (raw, via) => {
    if (typeof raw?.id === "string" && log.some((row) => row.envelope.id === raw.id)) return { stored: false }
    await N.verify(raw, via)
    stored.push(raw.id)
    log.push({ seq: last() + 1, envelope: raw })
    return { stored: true, seq: last() }
  }
  Object.assign(T, { localId: L.id, states: new Map(), cursors: new Map(), touched: new Map([[B.id, Date.now()]]), store: { db }, network: N, retryPending: async () => {}, announceSoon() {} })
  const connect = () => ({ identity: pub(B), positions, send: async (frame) => { sent.push(frame) }, closed: () => false })
  let peer = connect()
  const stale = new Set(), uncompared = new Set()
  const markStale = () => { for (const channel of T.state(peer).pulling) stale.add(channel) }
  const answers = [], used = new Set()
  let served = 0
  for (let step of steps) {
    sent = []
    if (corrected && step.type === "ih_page" && T.state(peer).pulling.has(step.channel_id)) {
      const whole = step
      step = fromTheCursor(T, peer, step)
      if (step.events.length < whole.events.length) used.add("overlap")
    }
    try {
      if (step === "reconnect") { peer = connect(); stale.clear(); uncompared.clear() }
      else if (step === "announce") await T.announce(peer)
      else if (step === "exchange") { uncompared.clear(); await T.exchange(peer) }
      else if (step === "reset") { markStale(); T.resetCursors() }
      else if (step === "tick") {
        await T.announce(peer)
        for (const channel of T.state(peer).remote.keys()) await T.pull(peer, channel)
      } else if (corrected && step.type === "ih_page" && T.state(peer).pulling.has(step.channel_id)) {
        const { remote } = T.state(peer), known = remote.has(step.channel_id)
        if (stale.delete(step.channel_id)) await stalePage(T, peer, step)
        else await T.frame(peer, structuredClone(step), JSON.stringify(step).length)
        if (!known && remote.has(step.channel_id)) uncompared.add(step.channel_id)
      } else if (corrected && step.type === "ih_have" && uncompared.delete(step.channel_id)) {
        T.state(peer).remote.delete(step.channel_id)
        await T.frame(peer, structuredClone(step), JSON.stringify(step).length)
      } else await T.frame(peer, structuredClone(step), JSON.stringify(step).length)
      const answer = sent.at(-1)
      if (corrected && step.type === "ih_pull" && answer?.type === "ih_page") {
        if (step.after >= served) served = answer.cursor
        else if (answer.cursor > served) {
          used.add("repeated")
          answer.events = answer.events.filter((event) => event.seq <= served)
          answer.cursor = served
        }
      }
      answers.push(JSON.parse(JSON.stringify(sent)))
    } catch {
      answers.push("error")
    }
  }
  return { steps: answers, stored, used: [...used], cursor: [...T.cursors.values()][0] ?? 0 }
}

for (const item of cases) {
  const pure = await reference(item, false)
  item.expected = await reference(item, true)
  item.differs = JSON.stringify(pure) !== JSON.stringify({ ...item.expected, used: [] })
}
process.stdout.write(`${JSON.stringify({ channel: CH, local: pub(L), peer: pub(B), members, cases })}\n`)
