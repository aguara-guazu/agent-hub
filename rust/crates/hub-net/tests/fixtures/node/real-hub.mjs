import readline from 'node:readline'
import { SharedNetwork } from '../real-network.mjs'
import { identity, publicIdentity, signature } from '../real-crypto.mjs'
import { codeKey, joinProof, joinProofV2, sameProof } from '../real-interhub.mjs'

const [bootstrapPort, topic, serverFlag, clientFlag, name = 'real-hub'] = process.argv.slice(2)
if (!bootstrapPort || !topic) throw new Error('usage: real-hub <bootstrap-port> <topic> <server> <client> [name]')

const print = value => process.stdout.write(`${JSON.stringify({ pid: process.pid, ...value })}\n`)
const who = await identity(undefined, name)
const settings = { bootstrap: [`127.0.0.1:${bootstrapPort}`], bind_host: '127.0.0.1' }
const wanted = [{ topic, server: serverFlag === '1', client: clientFlag === '1', refreshMs: 3_000 }]
const peers = new Map()
let joinKey = null
const pendingJoins = new Map()
const rosterFor = joiner => {
  const at = '1970-01-01T00:00:00.000Z'
  const member = hub => ({ hub_id: hub.id, peer_identity: publicIdentity(hub), leader_session_id: null, leader_label: hub.name, joined_at: at })
  const unsigned = {
    version: 1,
    channel: { id: '018f47f2-a600-7ba4-a43f-f4ac61844f4f', name: 'canal', description: null, creator_hub_id: who.id, created_at: at },
    members: [member(who), member(joiner)],
    issued_at: at,
  }
  return { ...unsigned, signature: signature(unsigned, who) }
}
const sharing = {
  identity: async () => who,
  markDirty () {},
  consumeDirty: () => false,
  applyPending: async () => {},
  syncSources: async () => ({ retryAt: null }),
  store: {
    db: {
      query: async sql => sql.includes('FROM settings') ? [{ value: settings }] : [],
    },
  },
}
const network = new SharedNetwork(sharing)
network.attach({
  topics: async () => wanted,
  connected: async peer => {
    peers.set(peer.identity.id, peer)
    print({
      event: 'connected',
      remote_name: peer.identity.name,
      local_noise: peer.localNoise,
      remote_noise: peer.remoteNoise,
    })
    await peer.send({ type: 'ih_probe', payload: 'N'.repeat(1_100_000) })
  },
  frame: async (peer, frame, bytes) => {
    print({ event: 'frame', remote_name: peer.identity.name, type: frame.type, marker: frame.marker, bytes })
    if (frame.type === 'ih_join' && joinKey) {
      const transcript = { request: frame.request, nonce: frame.nonce, joiner: peer.identity.id, creator: who.id, joiner_noise: peer.remoteNoise, creator_noise: peer.localNoise }
      const v2 = sameProof(joinProofV2(joinKey, 'join2', transcript), frame.proof)
      const v1 = !v2 && sameProof(joinProof(joinKey, 'join', transcript), frame.proof)
      if (!v1 && !v2) { await peer.send({ type: 'ih_join_result', request: frame.request, ok: false }); return }
      const roster = rosterFor(peer.identity), project = { status: 'none' }
      await peer.send(v2
        ? { type: 'ih_join_result', request: frame.request, version: 2, ok: true, proof: joinProofV2(joinKey, 'accept2', transcript, roster, project), roster, project }
        : { type: 'ih_join_result', request: frame.request, ok: true, proof: joinProof(joinKey, 'accept', transcript, roster), roster })
      print({ event: 'join_admitted', request: frame.request, version: v2 ? 2 : 1 })
    }
    if (frame.type === 'ih_join_result') {
      const pending = pendingJoins.get(frame.request)
      if (!pending || pending.peer !== peer || !frame.ok) return
      pendingJoins.delete(frame.request)
      const expected = pending.protocol === 2
        ? joinProofV2(pending.key, 'accept2', pending.transcript, frame.roster, frame.project)
        : joinProof(pending.key, 'accept', pending.transcript, frame.roster)
      if (sameProof(expected, frame.proof)) print({ event: 'join_complete', request: frame.request, version: pending.protocol })
    }
  },
  disconnected: peer => { peers.delete(peer.identity.id); print({ event: 'disconnected', remote_name: peer.identity.name }) },
  tick: async () => {},
  unanswered: () => print({ event: 'unanswered' }),
})
await network.start()
print({ event: 'ready', name })

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity })
rl.on('line', line => { void command(line) })
async function command (line) {
  let request
  try { request = JSON.parse(line) } catch { return }
  try {
    if (request.cmd === 'add_topic') {
      const prior = wanted.find(entry => entry.topic === request.topic)
      if (prior) { prior.server ||= request.server; prior.client ||= request.client }
      else wanted.push({ topic: request.topic, server: Boolean(request.server), client: Boolean(request.client), refreshMs: 3_000 })
      await network.refresh()
      print({ id: request.id, ok: true })
      return
    }
    if (request.cmd === 'remove_topic') {
      const index = wanted.findIndex(entry => entry.topic === request.topic)
      if (index >= 0) wanted.splice(index, 1)
      await network.refresh()
      print({ id: request.id, ok: true })
      return
    }
    if (request.cmd === 'send_deep') {
      let value = null
      for (let index = 0; index < request.depth; index++) value = { value }
      const peer = [...peers.values()][0]
      if (peer) await peer.send({ type: 'ih_deep', value })
      print({ id: request.id, ok: true, sent: Boolean(peer) })
      return
    }
    if (request.cmd === 'send_bulk') {
      const peer = [...peers.values()][0]
      const payload = 'x'.repeat(request.size)
      if (peer) await Promise.all(Array.from({ length: request.count }, (_, index) => peer.send({ type: 'ih_bulk', marker: String(index), payload })))
      print({ id: request.id, ok: true, sent: Boolean(peer) })
      return
    }
    if (request.cmd === 'set_join_code') {
      joinKey = codeKey(request.code)
      print({ id: request.id, ok: true })
      return
    }
    if (request.cmd === 'start_join') {
      const peer = [...peers.values()].find(candidate => candidate.topics().includes(request.topic))
      if (!peer) { print({ id: request.id, ok: true, sent: false }); return }
      const key = codeKey(request.code)
      const transcript = { request: request.request, nonce: request.nonce, joiner: who.id, creator: peer.identity.id, joiner_noise: peer.localNoise, creator_noise: peer.remoteNoise }
      const protocol = request.protocol === 1 ? 1 : 2
      const proof = protocol === 2 ? joinProofV2(key, 'join2', transcript) : joinProof(key, 'join', transcript)
      pendingJoins.set(request.request, { peer, key, transcript, protocol })
      await peer.send({ type: 'ih_join', request: request.request, nonce: request.nonce, proof, leader: { id: 'node-leader', label: 'Node leader' } })
      print({ id: request.id, ok: true, sent: true })
      return
    }
    if (request.cmd === 'try_join') {
      const peer = [...peers.values()].find(candidate => candidate.topics().includes(request.topic))
      if (peer) await peer.send({ type: 'ih_join', marker: request.marker })
      print({ id: request.id, ok: true, sent: Boolean(peer) })
      return
    }
    if (request.cmd === 'shutdown') {
      await cleanup(); print({ id: request.id, ok: true }); process.exit(0)
    }
  } catch (error) { print({ id: request.id, ok: false, error: error instanceof Error ? error.message : String(error) }) }
}

async function cleanup () {
  try { await network.stop() } catch {}
}
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => { void cleanup().finally(() => process.exit(0)) })
}
