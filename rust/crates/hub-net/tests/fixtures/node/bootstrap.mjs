import DHT from 'hyperdht'

const options = { ephemeral: false, firewalled: false, host: '127.0.0.1' }
const bootstrap = new DHT({ ...options, port: 0, bootstrap: [] })
await bootstrap.fullyBootstrapped()
const address = [{ host: '127.0.0.1', port: bootstrap.address().port }]
const nodes = [
  new DHT({ ...options, bootstrap: address }),
  new DHT({ ...options, bootstrap: address }),
]
await Promise.all(nodes.map(node => node.fullyBootstrapped()))
process.stdout.write(`${JSON.stringify({ event: 'ready', bootstrap_port: bootstrap.address().port, pid: process.pid })}\n`)

async function cleanup () {
  for (const node of [...nodes.reverse(), bootstrap]) {
    try { await node.destroy() } catch {}
  }
}
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => { void cleanup().finally(() => process.exit(0)) })
}
