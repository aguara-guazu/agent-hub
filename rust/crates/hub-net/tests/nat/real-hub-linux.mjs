import { pathToFileURL } from 'node:url'

const load = name => import(pathToFileURL(`${process.env.AGENTHUB_REFERENCE}/packages/memory/dist/sharing/${name}`).href)
const { SharedNetwork } = await load('network.js')
const { identity } = await load('crypto.js')

const [bootstrap, bindHost, topic, serverFlag, clientFlag, name = 'node-hub'] = process.argv.slice(2)
if (!bootstrap || !bindHost || !topic) {
  throw new Error('usage: real-hub-linux <bootstrap-host:port> <bind-host> <topic> <server> <client> [name]')
}
const print = value => process.stdout.write(`${JSON.stringify({ pid: process.pid, ...value })}\n`)
const who = await identity(undefined, name)
const settings = { bootstrap: [bootstrap], bind_host: bindHost }
const sharing = {
  identity: async () => who,
  markDirty () {},
  consumeDirty: () => false,
  applyPending: async () => {},
  syncSources: async () => ({ retryAt: null }),
  store: { db: { query: async sql => sql.includes('FROM settings') ? [{ value: settings }] : [] } },
}
const network = new SharedNetwork(sharing)
network.attach({
  topics: async () => [{ topic, server: serverFlag === '1', client: clientFlag === '1', refreshMs: 3_000 }],
  connected: async peer => {
    print({ event: 'connected', remote_name: peer.identity.name, local_noise: peer.localNoise, remote_noise: peer.remoteNoise })
    await peer.send({ type: 'ih_probe', payload: 'N'.repeat(1_100_000) })
  },
  frame: async (peer, frame, bytes) => print({ event: 'frame', remote_name: peer.identity.name, type: frame.type, bytes }),
  disconnected: peer => print({ event: 'disconnected', remote_name: peer.identity.name }),
  tick: async () => {},
  unanswered: () => print({ event: 'unanswered' }),
})
await network.start()
print({ event: 'ready', name })

async function cleanup () {
  try { await network.stop() } catch {}
}
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => { void cleanup().finally(() => process.exit(0)) })
}
