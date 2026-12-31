import { createRequire } from 'node:module'

const DHT = createRequire(`${process.env.AGENTHUB_REFERENCE}/package.json`)('hyperdht')

const [host, portText, ...bootstrapValues] = process.argv.slice(2)
if (!host || !portText) throw new Error('usage: dht-node <host> <port> [bootstrap-host:port ...]')
const bootstrap = bootstrapValues.map(value => {
  const index = value.lastIndexOf(':')
  return { host: value.slice(0, index), port: Number(value.slice(index + 1)) }
})
const node = new DHT({
  ephemeral: false,
  firewalled: false,
  host,
  port: Number(portText),
  bootstrap,
})
await node.fullyBootstrapped()
process.stdout.write(`${JSON.stringify({ event: 'ready', pid: process.pid, host, port: node.address().port })}\n`)

async function cleanup () {
  try { await node.destroy() } catch {}
}
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => { void cleanup().finally(() => process.exit(0)) })
}
