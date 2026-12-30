import readline from 'node:readline'
import { SharedNetwork } from '../real-network.mjs'
import { identity } from '../real-crypto.mjs'

const [bootstrapPort, topic, serverFlag, clientFlag, name = 'real-hub'] = process.argv.slice(2)
if (!bootstrapPort || !topic) throw new Error('usage: real-hub <bootstrap-port> <topic> <server> <client> [name]')

const print = value => process.stdout.write(`${JSON.stringify({ pid: process.pid, ...value })}\n`)
const who = await identity(undefined, name)
const settings = { bootstrap: [`127.0.0.1:${bootstrapPort}`], bind_host: '127.0.0.1' }
const wanted = [{ topic, server: serverFlag === '1', client: clientFlag === '1', refreshMs: 3_000 }]
const peers = new Map()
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
  frame: async (peer, frame, bytes) => print({ event: 'frame', remote_name: peer.identity.name, type: frame.type, marker: frame.marker, bytes }),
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
